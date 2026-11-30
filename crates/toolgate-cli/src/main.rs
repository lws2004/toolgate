//! toolgate 命令行入口。
//!
//! 子命令：
//!   serve              以 MCP stdio server 方式运行（供 agent 接入）
//!   status             打印进程身份 uid/gid（§17.2 权限越界）
//!   list               列出工具及其入参 schema
//!   call <tool> [json] 直接调用一次工具（调试用）
//!   config check       校验配置文件并打印六个槽位的最终绑定（§18.9）
//!   decide             调用 decide 槽位判定一次（调试用）
//!   summarize          调用 summarize 槽位摘要一段文本（调试用）
//!
//! 按职责拆成四个模块，本文件只保留入口、分派与命令编排：
//!   [args]    参数解析（声明式扫描器）
//!   [context] 配置加载与槽位上下文
//!   [render]  输出渲染与错误报告

mod args;
mod context;
mod render;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde_json::json;
use toolgate_core::config::{
    ConfigError, ConfigErrors, ResolvedConfig, default_config_path, load_config,
};
use toolgate_core::locale::{Language, localize_value, tf};
use toolgate_core::slm::SlotClient;
use toolgate_core::slots::{DecideInput, SlotKind, SummarizeInput};
use toolgate_core::tools::{Content, ToolContext, all_specs, dispatch};
use toolgate_mcp::McpServer;

use crate::args::{
    DecideArgs, SummarizeArgs, parse_call_args, parse_config_arg, parse_config_check_args,
    parse_decide_args, parse_socket_arg, parse_status_args, parse_summarize_args, usage_text,
};
use crate::context::{
    ConfigOutcome, SlotRow, build_context, decide_state, load_cli_config, slot_blocker_summary,
    slot_summary,
};
use crate::render::{
    identity_line, pretty_json, print_decide_outcome, print_slot_rows, print_summarize_outcome,
    report_errors, report_slot_error, slots_json, status_json,
};

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    init_logging(&args);
    let lang = Language::from_env();
    let usage = usage_text(lang);
    let Some(cmd) = args.first() else {
        eprintln!("{usage}");
        return ExitCode::FAILURE;
    };
    dispatch_cmd(lang, &usage, cmd.as_str(), &args[1..]).await
}

/// 启动期读取 --config 的 logging.level 作为默认日志级别（RUST_LOG 仍优先）。
fn init_logging(args: &[String]) {
    let default_level = early_log_level(args);
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_level)),
        )
        .init();
}

/// 子命令分派：只做路由，具体行为在各自的 handler。
async fn dispatch_cmd(lang: Language, usage: &str, cmd: &str, rest: &[String]) -> ExitCode {
    match cmd {
        "daemon" => cmd_daemon(lang, rest).await,
        "serve" => cmd_serve(lang, rest).await,
        "snapshot" => cmd_snapshot(lang, rest),
        "status" => cmd_status(lang, rest),
        "list" => cmd_list(lang, rest),
        "call" => cmd_call(lang, rest).await,
        "decide" => cmd_decide(lang, rest).await,
        "summarize" => cmd_summarize(lang, rest).await,
        "config" => cmd_config(lang, rest),
        "-h" | "--help" | "help" => {
            println!("{usage}");
            ExitCode::SUCCESS
        }
        other => {
            eprintln!(
                "{}",
                tf(
                    lang,
                    "未知子命令：{other}\n\n{USAGE}",
                    &[("other", other.to_owned()), ("USAGE", usage.to_owned())]
                )
            );
            ExitCode::FAILURE
        }
    }
}

async fn cmd_daemon(lang: Language, rest: &[String]) -> ExitCode {
    let Ok(socket_path) = parse_socket_arg(lang, rest) else {
        return ExitCode::FAILURE;
    };
    tracing::warn!(
        "{}",
        tf(
            lang,
            "toolgate daemon 启动：Unix socket {p}（govern / pre 接缝）",
            &[("p", socket_path.display().to_string())]
        )
    );
    toolgate_daemon::serve(&socket_path)
        .await
        .map(|()| ExitCode::SUCCESS)
        .unwrap_or_else(|e| {
            eprintln!(
                "{}",
                tf(lang, "daemon 异常退出：{e}", &[("e", e.to_string())])
            );
            ExitCode::FAILURE
        })
}

async fn cmd_serve(lang: Language, rest: &[String]) -> ExitCode {
    let Ok(config_path) = parse_config_arg(lang, rest) else {
        return ExitCode::FAILURE;
    };
    let Ok((ctx, rows)) = build_context(lang, config_path.as_deref()) else {
        return ExitCode::FAILURE;
    };
    tracing::warn!(
        "{}",
        tf(
            lang,
            "槽位绑定：{summary}",
            &[("summary", slot_summary(lang, &rows))]
        )
    );
    tracing::warn!(
        "{}",
        tf(
            lang,
            "判定能力：{state}",
            &[("state", decide_state(lang, &rows))]
        )
    );
    // §18.9 第四层：降级不能只出现在某一次工具返回里——启动时按原因聚合告警。
    if let Some(client) = ctx.slm.as_ref()
        && let Some(summary) = slot_blocker_summary(lang, client)
    {
        tracing::warn!("{summary}");
    }
    run_serve(ctx).await.map_or_else(
        |e| {
            eprintln!(
                "{}",
                tf(lang, "MCP server 异常退出：{e}", &[("e", e.to_string())])
            );
            ExitCode::FAILURE
        },
        |()| ExitCode::SUCCESS,
    )
}

fn cmd_snapshot(lang: Language, rest: &[String]) -> ExitCode {
    if rest.first().map(String::as_str) != Some("prune") {
        eprintln!("{}", tf(lang, "snapshot 需要子命令 prune。", &[]));
        return ExitCode::FAILURE;
    }
    let Ok(config_path) = parse_config_arg(lang, &rest[1..]) else {
        return ExitCode::FAILURE;
    };
    let Ok((ctx, _rows)) = build_context(lang, config_path.as_deref()) else {
        return ExitCode::FAILURE;
    };
    ctx.snapshots.prune_now().map_or_else(
        |e| {
            eprintln!("{}", tf(lang, "快照清理失败：{e}", &[("e", e.to_string())]));
            ExitCode::FAILURE
        },
        |(before, after)| {
            eprintln!(
                "{}",
                tf(
                    lang,
                    "快照清理完成：{before} → {after} 字节（释放 {freed}）",
                    &[
                        ("before", before.to_string()),
                        ("after", after.to_string()),
                        ("freed", before.saturating_sub(after).to_string()),
                    ]
                )
            );
            ExitCode::SUCCESS
        },
    )
}

fn cmd_status(lang: Language, rest: &[String]) -> ExitCode {
    let Ok(json_out) = parse_status_args(lang, rest) else {
        return ExitCode::FAILURE;
    };
    run_status(lang, json_out)
}

fn cmd_list(lang: Language, rest: &[String]) -> ExitCode {
    let Ok(config_path) = parse_config_arg(lang, rest) else {
        return ExitCode::FAILURE;
    };
    let Ok((ctx, rows)) = build_context(lang, config_path.as_deref()) else {
        return ExitCode::FAILURE;
    };
    for spec in all_specs() {
        let description = match lang {
            Language::En => spec.description_en,
            Language::Zh => spec.description,
        };
        println!("{}\n  {}", spec.name, description);
        println!(
            "  schema: {}",
            serde_json::to_string(&localize_value(lang, &spec.input_schema)).unwrap_or_default()
        );
        println!(
            "  output: {}",
            serde_json::to_string(&localize_value(lang, &spec.output_schema())).unwrap_or_default()
        );
        println!();
    }
    print_slot_rows(lang, &rows, ctx.slm.as_deref());
    ExitCode::SUCCESS
}

async fn cmd_call(lang: Language, rest: &[String]) -> ExitCode {
    let Ok(call_args) = parse_call_args(lang, rest) else {
        return ExitCode::FAILURE;
    };
    let Ok(ctx) = build_context(lang, call_args.config_path.as_deref()).map(|(ctx, _)| ctx) else {
        return ExitCode::FAILURE;
    };
    run_call(&call_args.tool, call_args.args, ctx)
        .await
        .unwrap_or_else(|e| {
            eprintln!("{e}");
            ExitCode::FAILURE
        })
}

async fn cmd_decide(lang: Language, rest: &[String]) -> ExitCode {
    let Ok(decide_args) = parse_decide_args(lang, rest) else {
        return ExitCode::FAILURE;
    };
    run_decide(lang, decide_args).await
}

async fn cmd_summarize(lang: Language, rest: &[String]) -> ExitCode {
    let Ok(summarize_args) = parse_summarize_args(lang, rest) else {
        return ExitCode::FAILURE;
    };
    run_summarize(lang, summarize_args).await
}

fn cmd_config(lang: Language, rest: &[String]) -> ExitCode {
    match rest.first().map(String::as_str) {
        Some("check") => {
            let Ok((config_path, json_out)) = parse_config_check_args(lang, &rest[1..]) else {
                return ExitCode::FAILURE;
            };
            run_config_check(lang, config_path.as_deref(), json_out)
        }
        Some(other) => {
            eprintln!(
                "{}",
                tf(
                    lang,
                    "未知 config 子命令：{other}",
                    &[("other", other.to_owned())]
                )
            );
            ExitCode::FAILURE
        }
        None => {
            eprintln!("{}", tf(lang, "config 需要子命令（当前只有 check）。", &[]));
            ExitCode::FAILURE
        }
    }
}

/// 加载配置；文件缺失 / 配置有误时按统一四段式报错，返回 None。
fn require_config(lang: Language, path: Option<&Path>, json_out: bool) -> Option<ResolvedConfig> {
    match load_cli_config(lang, path) {
        ConfigOutcome::Resolved(cfg) => Some(*cfg),
        ConfigOutcome::Missing => {
            report_errors(
                lang,
                &ConfigErrors {
                    items: vec![ConfigError {
                        code: "CONFIG_FILE_NOT_FOUND".to_owned(),
                        field: default_config_path().to_string_lossy().into_owned(),
                        value: None,
                        expected: tf(lang, "存在的配置文件路径", &[]),
                        fix: tf(lang, "检查路径或先创建文件", &[]),
                    }],
                },
                json_out,
            );
            None
        }
        ConfigOutcome::Failed(errors) => {
            report_errors(lang, &errors, json_out);
            None
        }
    }
}

/// 槽位必须绑定模型，否则给「绑定提示」并退出（§3.8 空槽位降级到机械路径）。
fn require_bound(lang: Language, cfg: &ResolvedConfig, slot: SlotKind) -> bool {
    if cfg
        .bindings
        .iter()
        .any(|b| b.slot == slot && b.model_id.is_some())
    {
        return true;
    }
    let name = slot.as_str();
    eprintln!(
        "{}",
        tf(
            lang,
            "{slot} 槽位未绑定模型。",
            &[("slot", name.to_owned())]
        )
    );
    eprintln!(
        "{}",
        tf(
            lang,
            "在配置的 models 里让某个模型的 serves 含 {slot}",
            &[("slot", name.to_owned())]
        )
    );
    false
}

/// decide：读配置 → 调 decide 槽位 → 打印每问概率与 §7.2 门控结论。
async fn run_decide(lang: Language, args: DecideArgs) -> ExitCode {
    let Some(state) = args.state else {
        eprintln!("{}", tf(lang, "decide 需要 --state。", &[]));
        return ExitCode::FAILURE;
    };
    if args.questions.is_empty() {
        eprintln!("{}", tf(lang, "decide 需要至少一个 --question。", &[]));
        return ExitCode::FAILURE;
    }
    let Some(cfg) = require_config(lang, args.config_path.as_deref(), args.json_out) else {
        return ExitCode::FAILURE;
    };
    if !require_bound(lang, &cfg, SlotKind::Decide) {
        return ExitCode::FAILURE;
    }

    let input = DecideInput {
        state: json!(state),
        images: None,
        questions: args.questions.clone(),
    };
    let client = SlotClient::new(cfg);
    match client.decide(&input).await {
        Ok(outcome) => print_decide_outcome(lang, &outcome, args.json_out),
        Err(err) => {
            report_slot_error(lang, &err);
            ExitCode::FAILURE
        }
    }
}

/// summarize：读配置 → 调 summarize 槽位 → 打印摘要文本。
async fn run_summarize(lang: Language, args: SummarizeArgs) -> ExitCode {
    let Some(text) = args.text else {
        eprintln!("{}", tf(lang, "summarize 需要 --text。", &[]));
        return ExitCode::FAILURE;
    };
    let Some(cfg) = require_config(lang, args.config_path.as_deref(), args.json_out) else {
        return ExitCode::FAILURE;
    };
    if !require_bound(lang, &cfg, SlotKind::Summarize) {
        return ExitCode::FAILURE;
    }

    let input = SummarizeInput {
        text,
        schema: None,
        max_tokens: None,
    };
    let client = SlotClient::new(cfg);
    match client.summarize(&input).await {
        Ok(outcome) => print_summarize_outcome(lang, &outcome, args.json_out),
        Err(err) => {
            report_slot_error(lang, &err);
            ExitCode::FAILURE
        }
    }
}

/// config check：只做语法 / 结构 / 语义三层校验，不加载模型（§18.9）。
fn run_config_check(lang: Language, config_path: Option<&Path>, json_out: bool) -> ExitCode {
    match load_cli_config(lang, config_path) {
        ConfigOutcome::Resolved(cfg) => {
            let cfg = *cfg;
            let rows = SlotRow::from_config(&cfg);
            if json_out {
                println!("{}", pretty_json(lang, &slots_json(&rows)));
            } else {
                println!("{}", tf(lang, "配置检查通过", &[]));
                print_slot_rows(lang, &rows, None);
            }
            ExitCode::SUCCESS
        }
        ConfigOutcome::Missing => {
            let rows = SlotRow::empty();
            if json_out {
                println!("{}", pretty_json(lang, &slots_json(&rows)));
            } else {
                println!(
                    "{}",
                    tf(lang, "未找到配置文件，使用内置默认（六个槽位全空）", &[])
                );
                print_slot_rows(lang, &rows, None);
            }
            ExitCode::SUCCESS
        }
        ConfigOutcome::Failed(errors) => {
            report_errors(lang, &errors, json_out);
            ExitCode::FAILURE
        }
    }
}

/// status：打印进程身份（§17.2 权限越界）。
///
/// 2026-07-28 无握手客户端不调 initialize 时，身份只能从命令行查看（§17.2）。
fn run_status(lang: Language, json_out: bool) -> ExitCode {
    let identity = toolgate_core::tools::bash::identity();
    if json_out {
        println!("{}", pretty_json(lang, &status_json(identity)));
    } else {
        println!("{}", identity_line(lang, identity));
    }
    ExitCode::SUCCESS
}

/// 启动期读取 --config 的 logging.level 作为默认日志级别（RUST_LOG 仍优先）。
fn early_log_level(args: &[String]) -> String {
    let mut i = 0;
    let cfg_path = std::iter::from_fn(|| {
        let arg = args.get(i)?;
        let found = if arg == "--config" {
            let value = args.get(i + 1).map(PathBuf::from);
            i += 2;
            value
        } else {
            let value = arg.strip_prefix("--config=").map(PathBuf::from);
            i += 1;
            value
        };
        Some(found)
    })
    .flatten()
    .last();
    let path = cfg_path.unwrap_or_else(default_config_path);
    match load_config(&path) {
        Ok(Some(cfg)) => cfg.logging.level,
        _ => "warn".to_owned(),
    }
}

async fn run_serve(ctx: ToolContext) -> anyhow::Result<()> {
    let mut server = McpServer::new(ctx);
    server.serve_stdio().await
}

async fn run_call(
    tool: &str,
    args: serde_json::Value,
    ctx: ToolContext,
) -> anyhow::Result<ExitCode> {
    let resp = dispatch(tool, &args, &ctx).await;
    match resp {
        Ok(r) => {
            print_content(&r.content);
            if !r.meta.is_null() {
                eprintln!("meta: {}", serde_json::to_string_pretty(&r.meta)?);
            }
            Ok(if r.is_error {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        Err(e) => {
            eprintln!("{e}");
            Ok(ExitCode::FAILURE)
        }
    }
}

fn print_content(blocks: &[Content]) {
    for block in blocks {
        match block {
            Content::Text(t) => println!("{t}"),
            Content::Image { mime_type, .. } => println!("[image block: {mime_type}]"),
        }
    }
}
