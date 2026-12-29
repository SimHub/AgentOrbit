mod mcp;
mod tui;

use agentorbit_core::{
    default_config_path, detect_git_branch, estimate_cost, load_config_from, now_epoch_secs,
    resolve_path, scan_agents_with_config, watch_paths_for, AgentRunState, AgentSnapshot,
    OrbitWatcher, TaskStepStatus,
};
use std::env;
use std::time::Duration;

fn main() {
    let args: Vec<String> = env::args().collect();
    let subcmd = args.get(1).map(String::as_str).unwrap_or("scan");
    let as_json = args.iter().any(|a| a == "--json");

    match subcmd {
        "--version" | "-V" | "version" => {
            println!("AgentOrbit v{}", env!("CARGO_PKG_VERSION"));
        }
        "--help" | "-h" | "help" => {
            println!("AgentOrbit v{}", env!("CARGO_PKG_VERSION"));
            println!("Usage: agentorbit <tui|bar|scan|watch|branch|mcp|--version> [--json|--ansi]");
        }
        "bar" => {
            let use_ansi = args.iter().any(|a| a == "--ansi");
            let cfg = load_config_from(&default_config_path());
            let (_, snapshots) = scan_agents_with_config(&cfg, 8);
            render_status_bar(&snapshots, use_ansi);
        }
        "mcp" => {
            if let Err(err) = mcp::run_mcp_server() {
                eprintln!("AgentOrbit MCP server error: {err}");
            }
        }
        "tui" => {
            if let Err(err) = tui::run_tui() {
                eprintln!("AgentOrbit TUI error: {err}");
            }
        }
        "branch" => {
            let target = args.get(2).map(String::as_str).unwrap_or(".");
            let resolved = resolve_path(target);
            let branch = detect_git_branch(&resolved).unwrap_or_else(|| "—".to_string());
            println!("Path:   {}", resolved.display());
            println!("Branch: {}", branch);
        }
        "watch" => {
            let cfg = load_config_from(&default_config_path());
            let (discovered, snapshots) = scan_agents_with_config(&cfg, 8);
            render_snapshots(&snapshots, as_json);
            let paths = watch_paths_for(&discovered);
            let Ok(mut watcher) = OrbitWatcher::start(&paths, Duration::from_millis(300)) else {
                eprintln!("Failed to start filesystem watcher.");
                return;
            };
            loop {
                if watcher.wait_for_change(Duration::from_secs(5)) {
                    let cfg = load_config_from(&default_config_path());
                    let (_, updated) = scan_agents_with_config(&cfg, 8);
                    render_snapshots(&updated, as_json);
                }
            }
        }
        _ => {
            let cfg = load_config_from(&default_config_path());
            let (_, snapshots) = scan_agents_with_config(&cfg, 8);
            render_snapshots(&snapshots, as_json);
        }
    }
}

fn render_status_bar(snapshots: &[AgentSnapshot], use_ansi: bool) {
    let now = now_epoch_secs();
    let mut parts: Vec<String> = Vec::new();
    let mut entries: Vec<(u8, &AgentSnapshot)> = snapshots
        .iter()
        .filter_map(|s| {
            let all_done = !s.task_steps.is_empty()
                && s.task_steps
                    .iter()
                    .all(|st| matches!(st.status, TaskStepStatus::Done | TaskStepStatus::Skipped));
            let recently_done = !s.state.is_active_or_waiting()
                && all_done
                && s.last_updated_epoch.is_some_and(|ts| now - ts <= 300);
            if s.state == AgentRunState::NeedsInput {
                Some((0, s))
            } else if s.state == AgentRunState::Running {
                Some((1, s))
            } else if recently_done {
                Some((2, s))
            } else {
                None
            }
        })
        .collect();
    entries.sort_by_key(|(prio, _)| *prio);

    if entries.is_empty() {
        if use_ansi {
            println!("\x1b[90m○ Idle\x1b[0m");
        } else {
            println!("○ Idle");
        }
        return;
    }

    let max_items = 6usize;
    let shown = if entries.len() > max_items {
        max_items - 1
    } else {
        entries.len()
    };

    for (prio, snap) in entries.iter().take(shown) {
        let token = match (prio, use_ansi) {
            (0, true) => format!("\x1b[38;5;214m[!] {}\x1b[0m", snap.project_name),
            (0, false) => format!("[!] {}", snap.project_name),
            (1, true) => format!("\x1b[38;5;39m[●] {}\x1b[0m", snap.project_name),
            (1, false) => format!("[●] {}", snap.project_name),
            (_, true) => format!("\x1b[38;5;41m[✓] {}\x1b[0m", snap.project_name),
            (_, false) => format!("[✓] {}", snap.project_name),
        };
        parts.push(token);
    }

    if entries.len() > shown {
        let extra = entries.len() - shown;
        if use_ansi {
            parts.push(format!("\x1b[90m+{extra}\x1b[0m"));
        } else {
            parts.push(format!("+{extra}"));
        }
    }

    println!("{}", parts.join("  "));
}

fn render_snapshots(snapshots: &[AgentSnapshot], as_json: bool) {
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(snapshots).unwrap_or_else(|_| "[]".to_string())
        );
        return;
    }

    println!("AgentOrbit v2 Core CLI ({})", env!("CARGO_PKG_VERSION"));
    if snapshots.is_empty() {
        println!("No local agent sessions discovered.");
        return;
    }

    for snap in snapshots {
        let branch = snap.git_branch.as_deref().unwrap_or("—");
        let cost = estimate_cost(&snap.usage, &snap.model_name)
            .map(|c| format!(" | {}", c.formatted()))
            .unwrap_or_default();
        let reason = snap
            .interaction_reason
            .as_deref()
            .map(|r| format!(" ({r})"))
            .unwrap_or_default();
        println!(
            "[{:<11}] {:<11} | {:<18} | {:<14} | {}{}{}",
            snap.state.canonical_key(),
            snap.agent_label,
            snap.project_name,
            branch,
            snap.model_name,
            cost,
            reason
        );
    }
}
