//! CLI 参数解析。
//!
//! 所有子命令共用一套声明式扫描器 [`scan`]：规格声明接受哪些开关，
//! 扫描器负责缺值 / 未知参数的报错。各 `parse_*` 只做「取字段 + 构造」，
//! 用 `Option` / `Result` 组合子表达，不再重复命令式循环。

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;

use toolgate_core::locale::{Language, tf};

pub(crate) const USAGE: &str = "\
用法: toolgate <子命令> [参数]

子命令:
  daemon                常驻运行感知治理 daemon（Unix socket，暴露 govern / pre 接缝）
  serve                 以 MCP stdio server 方式运行，供 agent 客户端接入
  status                打印进程身份 uid/gid，供无握手客户端核对权限（§17.2）
  list                  列出全部工具与入参 schema
  call <工具名> [JSON]   直接调用一次工具，参数是 JSON 对象（调试用）
  config check          校验配置文件并打印六个槽位的最终绑定（§18.9）
  decide                调用 decide 槽位判定一次并打印概率与门控结论（调试用）
  summarize             调用 summarize 槽位摘要一段文本（调试用）
  snapshot prune        按 snapshot 策略清理工作区快照（运维 / cron）

选项:
  --config <路径>       指定配置文件路径（默认 ~/.toolgate/config.yaml）
  --json                config check / decide / summarize / status 以 JSON 输出结果
  --state <文本>        decide 的待判定状态（必填）
  --question <问题>     decide 的判定问题，可重复（至少一个）
  --text <文本>        summarize 的待摘要文本（必填）

说明:
  serve / list / call 启动时按 --config 加载配置并注入槽位客户端；
  配置文件不存在不算错误，槽位全空（§3.8）。

示例:
  toolgate serve
  toolgate list --config ~/.toolgate/config.yaml
  toolgate config check
  toolgate decide --state \"The sky is blue.\" --question \"Is the sky blue?\"
  toolgate call read '{\"path\":\"Cargo.toml\"}'
";

pub(crate) const USAGE_EN: &str = "\
Usage: toolgate <subcommand> [args]

Subcommands:
  daemon                Run the long-lived governance daemon (Unix socket; govern / pre seams)
  serve                 Run as an MCP stdio server for agent clients
  status                Print the process identity uid/gid for handshake-less clients (§17.2)
  list                  List all tools and their input schemas
  call <tool> [JSON]     Invoke one tool directly (debug only)
  config check          Validate the config file and print the six slot bindings (§18.9)
  decide                Run one decide-slot judgment and print probabilities and the gate
  summarize             Summarize a text with the summarize slot (debug only)
  snapshot prune        Prune workspace snapshots per the snapshot policy (ops/cron)

Options:
  --config <path>       Config file path (default ~/.toolgate/config.yaml)
  --json                Print the config check, decide, summarize and status results as JSON
  --state <text>        State to judge for decide (required)
  --question <question> Decision question for decide; repeatable (at least one)
  --text <text>         Text to summarize for the summarize subcommand (required)

Notes:
  serve / list / call load the config at startup and inject the slot client;
  a missing config file is not an error, all slots stay empty (§3.8).

Examples:
  toolgate serve
  toolgate list --config ~/.toolgate/config.yaml
  toolgate config check
  toolgate decide --state \"The sky is blue.\" --question \"Is the sky blue?\"
  toolgate call read '{\"path\":\"Cargo.toml\"}'
";

const NEED_CONFIG: &str = "--config 需要一个路径参数。";
const NEED_SOCKET: &str = "--socket 需要一个路径参数。";
const NEED_TEXT: &str = "--text 需要一个文本参数。";
const NEED_STATE: &str = "--state 需要一个文本参数。";
const NEED_QUESTION: &str = "--question 需要一个文本参数。";
const JSON_SWITCH: &[&str] = &["--json"];

/// 一个子命令的参数规格：声明接受哪些开关，缺值时给什么提示。
pub(crate) struct ArgSpec {
    /// 带值、只取最后一次的开关：`(开关, 缺值提示)`。
    pub(crate) valued: &'static [(&'static str, &'static str)],
    /// 带值、可重复的开关：`(开关, 缺值提示)`。
    pub(crate) multi: &'static [(&'static str, &'static str)],
    /// 布尔开关。
    pub(crate) switches: &'static [&'static str],
    /// 是否把不在规格内的参数当位置参数收集（`call` 用）。
    pub(crate) positional: bool,
}

/// 扫描结果：单值 / 多值 / 布尔开关 / 位置参数，按名字取值。
#[derive(Default)]
pub(crate) struct ArgValues {
    singles: HashMap<&'static str, String>,
    multis: HashMap<&'static str, Vec<String>>,
    switches: Vec<String>,
    positionals: Vec<String>,
}

impl ArgValues {
    pub(crate) fn value(&self, flag: &str) -> Option<&str> {
        self.singles.get(flag).map(String::as_str)
    }

    pub(crate) fn values(&self, flag: &str) -> &[String] {
        self.multis.get(flag).map(Vec::as_slice).unwrap_or_default()
    }

    pub(crate) fn has(&self, flag: &str) -> bool {
        self.switches.iter().any(|s| s == flag)
    }

    pub(crate) fn positionals(&self) -> &[String] {
        &self.positionals
    }
}

/// 一个参数 token 的类别：扫描器只按类别分派，不再堆四路 if-else。
enum TokenKind {
    /// 带值开关：开关名、缺值提示、是否可重复（可重复则追加，否则覆盖）。
    Valued {
        flag: &'static str,
        hint: &'static str,
        multi: bool,
    },
    /// 布尔开关。
    Switch,
    /// 位置参数（`call` 用）。
    Positional,
    /// 未知参数。
    Unknown,
}

/// 按规格把一个 token 归类；分类顺序与替换前保持一致。
fn classify(arg: &str, spec: &ArgSpec) -> TokenKind {
    if let Some(&(flag, hint)) = spec
        .valued
        .iter()
        .chain(spec.multi.iter())
        .find(|&&(name, _)| name == arg)
    {
        TokenKind::Valued {
            flag,
            hint,
            multi: spec.multi.iter().any(|&(name, _)| name == arg),
        }
    } else if spec.switches.contains(&arg) {
        TokenKind::Switch
    } else if spec.positional {
        TokenKind::Positional
    } else {
        TokenKind::Unknown
    }
}

/// 按规格扫描参数；遇首个未知开关或缺值即报错退出（保持原解析语义）。
pub(crate) fn scan(lang: Language, args: &[String], spec: &ArgSpec) -> Result<ArgValues, ExitCode> {
    let mut out = ArgValues::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match classify(arg, spec) {
            TokenKind::Valued { flag, hint, multi } => {
                let Some(value) = args.get(i + 1) else {
                    return Err(missing_value(lang, hint));
                };
                if multi {
                    out.multis.entry(flag).or_default().push(value.clone());
                } else {
                    out.singles.insert(flag, value.clone());
                }
                i += 2;
            }
            TokenKind::Switch => {
                out.switches.push(arg.to_owned());
                i += 1;
            }
            TokenKind::Positional => {
                out.positionals.push(arg.to_owned());
                i += 1;
            }
            TokenKind::Unknown => return Err(unknown_arg(lang, arg)),
        }
    }
    Ok(out)
}

fn missing_value(lang: Language, hint: &str) -> ExitCode {
    eprintln!("{}", tf(lang, hint, &[]));
    ExitCode::FAILURE
}

fn unknown_arg(lang: Language, arg: &str) -> ExitCode {
    eprintln!(
        "{}",
        tf(lang, "未知参数：{other}", &[("other", arg.to_owned())])
    );
    ExitCode::FAILURE
}

/// 解析 daemon 的 --socket 参数（缺省 .toolgate/daemon.sock，相对工作目录）。
pub(crate) fn parse_socket_arg(lang: Language, args: &[String]) -> Result<PathBuf, ExitCode> {
    const SPEC: ArgSpec = ArgSpec {
        valued: &[("--socket", NEED_SOCKET)],
        multi: &[],
        switches: &[],
        positional: false,
    };
    Ok(scan(lang, args, &SPEC)?
        .value("--socket")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".toolgate/daemon.sock")))
}

/// 解析 serve / list / snapshot 的 --config 参数。
pub(crate) fn parse_config_arg(
    lang: Language,
    args: &[String],
) -> Result<Option<PathBuf>, ExitCode> {
    const SPEC: ArgSpec = ArgSpec {
        valued: &[("--config", NEED_CONFIG)],
        multi: &[],
        switches: &[],
        positional: false,
    };
    Ok(scan(lang, args, &SPEC)?
        .value("--config")
        .map(PathBuf::from))
}

/// 解析 config check 的 --config / --json 参数。
pub(crate) fn parse_config_check_args(
    lang: Language,
    args: &[String],
) -> Result<(Option<PathBuf>, bool), ExitCode> {
    const SPEC: ArgSpec = ArgSpec {
        valued: &[("--config", NEED_CONFIG)],
        multi: &[],
        switches: JSON_SWITCH,
        positional: false,
    };
    let values = scan(lang, args, &SPEC)?;
    Ok((
        values.value("--config").map(PathBuf::from),
        values.has("--json"),
    ))
}

/// summarize 子命令的参数。
pub(crate) struct SummarizeArgs {
    pub(crate) config_path: Option<PathBuf>,
    pub(crate) text: Option<String>,
    pub(crate) json_out: bool,
}

/// 解析 summarize 的 --config / --text / --json 参数。
pub(crate) fn parse_summarize_args(
    lang: Language,
    args: &[String],
) -> Result<SummarizeArgs, ExitCode> {
    const SPEC: ArgSpec = ArgSpec {
        valued: &[("--config", NEED_CONFIG), ("--text", NEED_TEXT)],
        multi: &[],
        switches: JSON_SWITCH,
        positional: false,
    };
    let values = scan(lang, args, &SPEC)?;
    Ok(SummarizeArgs {
        config_path: values.value("--config").map(PathBuf::from),
        text: values.value("--text").map(str::to_owned),
        json_out: values.has("--json"),
    })
}

/// decide 子命令的参数。
pub(crate) struct DecideArgs {
    pub(crate) config_path: Option<PathBuf>,
    pub(crate) state: Option<String>,
    pub(crate) questions: Vec<String>,
    pub(crate) json_out: bool,
}

/// 解析 decide 的 --config / --state / --question / --json 参数。
pub(crate) fn parse_decide_args(lang: Language, args: &[String]) -> Result<DecideArgs, ExitCode> {
    const SPEC: ArgSpec = ArgSpec {
        valued: &[("--config", NEED_CONFIG), ("--state", NEED_STATE)],
        multi: &[("--question", NEED_QUESTION)],
        switches: JSON_SWITCH,
        positional: false,
    };
    let values = scan(lang, args, &SPEC)?;
    Ok(DecideArgs {
        config_path: values.value("--config").map(PathBuf::from),
        state: values.value("--state").map(str::to_owned),
        questions: values.values("--question").to_vec(),
        json_out: values.has("--json"),
    })
}

/// 解析 status 的 --json 开关。
pub(crate) fn parse_status_args(lang: Language, args: &[String]) -> Result<bool, ExitCode> {
    const SPEC: ArgSpec = ArgSpec {
        valued: &[],
        multi: &[],
        switches: JSON_SWITCH,
        positional: false,
    };
    Ok(scan(lang, args, &SPEC)?.has("--json"))
}

/// call 子命令的参数：工具名、JSON 入参、配置文件路径。
pub(crate) struct CallArgs {
    pub(crate) tool: String,
    pub(crate) args: serde_json::Value,
    pub(crate) config_path: Option<PathBuf>,
}

/// 解析 call 的位置参数与 --config。
///
/// 位置参数保持既有语义：第 1 个是工具名，第 2 个是 JSON 入参；
/// --config 可放在任意位置；其余参数也按位置参数收集（与原行为一致）。
pub(crate) fn parse_call_args(lang: Language, args: &[String]) -> Result<CallArgs, ExitCode> {
    const SPEC: ArgSpec = ArgSpec {
        valued: &[("--config", NEED_CONFIG)],
        multi: &[],
        switches: &[],
        positional: true,
    };
    let values = scan(lang, args, &SPEC)?;
    let Some((tool, rest)) = values.positionals().split_first() else {
        eprintln!(
            "{}",
            tf(
                lang,
                "call 需要工具名。\n\n{USAGE}",
                &[("USAGE", usage_text(lang))]
            )
        );
        return Err(ExitCode::FAILURE);
    };
    let raw = rest.first().map(String::as_str).unwrap_or("{}");
    let parsed = serde_json::from_str(raw).map_err(|e| {
        eprintln!(
            "{}",
            tf(lang, "参数不是合法 JSON：{e}", &[("e", e.to_string())])
        );
        ExitCode::FAILURE
    })?;
    Ok(CallArgs {
        tool: tool.clone(),
        args: parsed,
        config_path: values.value("--config").map(PathBuf::from),
    })
}

/// 按用户语言取用法文本。
pub(crate) fn usage_text(lang: Language) -> String {
    match lang {
        Language::En => USAGE_EN.to_owned(),
        Language::Zh => USAGE.to_owned(),
    }
}
