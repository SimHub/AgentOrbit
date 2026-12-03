use crate::config::OrbitConfig;
use crate::cost::estimate_cost;
use crate::models::AgentSnapshot;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetSeverity {
    Ok = 0,
    Warm = 1,
    Hot = 2,
    Meltdown = 3,
}

impl BudgetSeverity {
    pub fn from_percent(pct: u16) -> Self {
        if pct >= 100 {
            Self::Meltdown
        } else if pct >= 90 {
            Self::Hot
        } else if pct >= 75 {
            Self::Warm
        } else {
            Self::Ok
        }
    }

    pub fn is_alert(self) -> bool {
        self != Self::Ok
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBudgetStatus {
    pub severity: BudgetSeverity,
    pub percent: u16,
    pub used_tokens: u64,
    pub limit_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DailyBudgetStatus {
    pub severity: BudgetSeverity,
    pub token_percent: u16,
    pub usd_percent: u16,
    pub peak_percent: u16,
    pub daily_tokens: u64,
    pub daily_token_limit: u64,
    pub daily_usd: f64,
    pub daily_usd_limit: f64,
    pub snoozed: bool,
    pub worst_session_id: Option<String>,
    pub worst_session_project: Option<String>,
    pub worst_session_percent: u16,
}

fn ratio_percent(used: f64, limit: f64) -> u16 {
    if limit <= 0.0 || used <= 0.0 {
        return 0;
    }
    ((used / limit) * 100.0).round().clamp(0.0, 999.0) as u16
}

/// Evaluates the per-session token budget for a single snapshot.
/// Pure in-memory math — zero I/O, zero allocations.
pub fn evaluate_session_budget(
    snapshot: &AgentSnapshot,
    config: &OrbitConfig,
    now_epoch: i64,
) -> Option<SessionBudgetStatus> {
    if config.budget_alarm_mode == "off" || config.budget_session_tokens == 0 {
        return None;
    }
    if config.budget_snooze_until_epoch > now_epoch {
        return None;
    }
    let used = snapshot.usage.session_total_tokens?;
    if used == 0 {
        return None;
    }
    let pct = ratio_percent(used as f64, config.budget_session_tokens as f64);
    Some(SessionBudgetStatus {
        severity: BudgetSeverity::from_percent(pct),
        percent: pct,
        used_tokens: used,
        limit_tokens: config.budget_session_tokens,
    })
}

/// Evaluates the rolling 24h daily token + USD budget across all snapshots,
/// plus tracks the hottest individual session.
pub fn evaluate_daily_budget(
    snapshots: &[AgentSnapshot],
    config: &OrbitConfig,
    now_epoch: i64,
) -> DailyBudgetStatus {
    let snoozed = config.budget_snooze_until_epoch > now_epoch;
    let enabled = config.budget_alarm_mode != "off";

    let mut daily_tokens: u64 = 0;
    let mut daily_usd: f64 = 0.0;
    let mut worst_session_id: Option<String> = None;
    let mut worst_session_project: Option<String> = None;
    let mut worst_session_percent: u16 = 0;

    for snap in snapshots {
        let tok = snap.usage.session_total_tokens.unwrap_or(0);
        let is_today = snap
            .last_updated_epoch
            .is_some_and(|ts| now_epoch.saturating_sub(ts) <= 86_400);

        if is_today {
            daily_tokens = daily_tokens.saturating_add(tok);
            if let Some(cost) = estimate_cost(&snap.usage, &snap.model_name) {
                daily_usd += cost.amount_usd;
            }
        }

        if enabled && config.budget_session_tokens > 0 && tok > 0 {
            let spct = ratio_percent(tok as f64, config.budget_session_tokens as f64);
            if spct > worst_session_percent {
                worst_session_percent = spct;
                worst_session_id = Some(snap.id());
                worst_session_project = Some(snap.project_name.clone());
            }
        }
    }

    let daily_usd_limit = config.budget_daily_usd_cents as f64 / 100.0;
    let token_percent = if config.budget_daily_tokens > 0 {
        ratio_percent(daily_tokens as f64, config.budget_daily_tokens as f64)
    } else {
        0
    };
    let usd_percent = if daily_usd_limit > 0.0 {
        ratio_percent(daily_usd, daily_usd_limit)
    } else {
        0
    };

    let peak_percent = token_percent.max(usd_percent).max(worst_session_percent);
    let severity = if !enabled || snoozed {
        BudgetSeverity::Ok
    } else {
        BudgetSeverity::from_percent(peak_percent)
    };

    DailyBudgetStatus {
        severity,
        token_percent,
        usd_percent,
        peak_percent,
        daily_tokens,
        daily_token_limit: config.budget_daily_tokens,
        daily_usd,
        daily_usd_limit,
        snoozed,
        worst_session_id,
        worst_session_project,
        worst_session_percent,
    }
}

/// Deterministic, short space/orbit quip for HUD & TUI alarm banners.
pub fn budget_quip(severity: BudgetSeverity, is_de: bool, seed: usize) -> &'static str {
    const WARM_DE: [&str; 3] = [
        "Triebwerke werden warm",
        "Token-Tank bei Reserve",
        "Reisehöhe wird teuer",
    ];
    const HOT_DE: [&str; 3] = [
        "Hitzeschild aktiv!",
        "Noch <10% Sprit im Tank",
        "Wiedereintritt in die Kreditkarte",
    ];
    const MELT_DE: [&str; 3] = [
        "Houston, wir verbrennen Budget!",
        "Dein Agent kauft die Cloud leer",
        "Token-Reaktor überkritisch!",
    ];

    const WARM_EN: [&str; 3] = [
        "Thrusters warming up",
        "Token tank running warm",
        "Entering pricey orbit",
    ];
    const HOT_EN: [&str; 3] = [
        "Heat shield engaged!",
        "Less than 10% fuel left",
        "Re-entry into your wallet",
    ];
    const MELT_EN: [&str; 3] = [
        "Houston, we're burning budget!",
        "Your agent is buying the cloud",
        "Token reactor critical!",
    ];

    match (severity, is_de) {
        (BudgetSeverity::Ok, true) => "Orbit stabil",
        (BudgetSeverity::Ok, false) => "Orbit nominal",
        (BudgetSeverity::Warm, true) => WARM_DE[seed % WARM_DE.len()],
        (BudgetSeverity::Warm, false) => WARM_EN[seed % WARM_EN.len()],
        (BudgetSeverity::Hot, true) => HOT_DE[seed % HOT_DE.len()],
        (BudgetSeverity::Hot, false) => HOT_EN[seed % HOT_EN.len()],
        (BudgetSeverity::Meltdown, true) => MELT_DE[seed % MELT_DE.len()],
        (BudgetSeverity::Meltdown, false) => MELT_EN[seed % MELT_EN.len()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AgentKind, AgentRunState, UsageMetrics};

    fn sample_snap(id: &str, tokens: u64, usd: Option<f64>, ts: i64) -> AgentSnapshot {
        let mut s = AgentSnapshot::placeholder(AgentKind::Codex, AgentRunState::Running, None);
        s.session_id = id.to_string();
        s.project_name = format!("Proj-{id}");
        s.model_name = "claude-sonnet-4".to_string();
        s.last_updated_epoch = Some(ts);
        s.usage = UsageMetrics {
            session_total_tokens: Some(tokens),
            recorded_cost_usd: usd,
            ..Default::default()
        };
        s
    }

    #[test]
    fn evaluates_session_and_daily_budget_thresholds() {
        let now = 1_750_000_000;
        let mut cfg = OrbitConfig::default();
        cfg.budget_alarm_mode = "orbit".to_string();
        cfg.budget_session_tokens = 500_000;
        cfg.budget_daily_tokens = 1_000_000;
        cfg.budget_daily_usd_cents = 1000; // $10.00

        let s1 = sample_snap("a", 400_000, Some(4.0), now - 60);
        let sess = evaluate_session_budget(&s1, &cfg, now).unwrap();
        assert_eq!(sess.percent, 80);
        assert_eq!(sess.severity, BudgetSeverity::Warm);

        let s2 = sample_snap("b", 550_000, Some(7.0), now - 120);
        let daily = evaluate_daily_budget(&[s1, s2], &cfg, now);
        assert_eq!(daily.daily_tokens, 950_000);
        assert_eq!(daily.token_percent, 95);
        assert_eq!(daily.usd_percent, 110);
        assert_eq!(daily.worst_session_percent, 110);
        assert_eq!(daily.severity, BudgetSeverity::Meltdown);
    }

    #[test]
    fn respects_snooze_and_off_mode() {
        let now = 1_750_000_000;
        let mut cfg = OrbitConfig::default();
        cfg.budget_session_tokens = 100_000;
        cfg.budget_snooze_until_epoch = now + 3600;

        let s = sample_snap("a", 250_000, Some(25.0), now - 10);
        assert!(evaluate_session_budget(&s, &cfg, now).is_none());
        let daily = evaluate_daily_budget(&[s.clone()], &cfg, now);
        assert!(daily.snoozed);
        assert_eq!(daily.severity, BudgetSeverity::Ok);

        cfg.budget_snooze_until_epoch = 0;
        cfg.budget_alarm_mode = "off".to_string();
        assert!(evaluate_session_budget(&s, &cfg, now).is_none());
        let daily_off = evaluate_daily_budget(&[s], &cfg, now);
        assert_eq!(daily_off.severity, BudgetSeverity::Ok);
    }
}
