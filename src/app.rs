//! Application state: latest UPS variables, time-series history, log, UI state.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Instant;

use ratatui::layout::Rect;
use ratatui::widgets::{ListState, TableState};

/// How much history the charts display, in seconds.
pub const HIST_SECS: f64 = 900.0;

pub enum Update {
    Vars(BTreeMap<String, String>),
    /// Instant commands the device supports: (name, description).
    Cmds(Vec<(String, String)>),
    /// Names of variables the device reports as writable.
    Rw(Vec<String>),
    Error(String),
    /// A log line that is not a command result.
    Note(String),
    /// Outcome of a dispatched command, carrying the command itself so
    /// failure handling never has to reverse-parse a display label.
    CmdResult {
        work: WorkerCmd,
        result: String,
    },
}

pub enum WorkerCmd {
    /// Instant command. `id` ties it to the overlay entry it created
    /// via `pending_set` (0 = it created none).
    Inst { cmd: String, id: u64 },
    /// SET VAR. `id` ties it to its overlay entry.
    Set {
        name: String,
        value: String,
        id: u64,
    },
}

impl WorkerCmd {
    /// Human-readable form for the command log.
    pub fn label(&self) -> String {
        match self {
            WorkerCmd::Inst { cmd, .. } => cmd.clone(),
            WorkerCmd::Set { name, value, .. } => format!("SET {name}={value}"),
        }
    }

    /// The variable this command's overlay entry lives under, if any.
    fn overlay_key(&self) -> Option<&str> {
        match self {
            WorkerCmd::Inst { cmd, .. } if cmd.starts_with("beeper.") => Some("ups.beeper.status"),
            WorkerCmd::Inst { .. } => None,
            WorkerCmd::Set { name, .. } => Some(name),
        }
    }

    fn id(&self) -> u64 {
        match self {
            WorkerCmd::Inst { id, .. } | WorkerCmd::Set { id, .. } => *id,
        }
    }
}

/// One in-flight write awaiting device confirmation.
struct PendingWrite {
    /// Value the variable is expected to become.
    expected: String,
    /// Device-reported value at dispatch time: needed to tell a genuine
    /// confirmation from a stale poll that coincidentally matches the
    /// expectation (an A→B→A sequence).
    baseline: Option<String>,
    /// Whether this write superseded an already in-flight write for the same
    /// variable. Only then is a poll matching `baseline` ambiguous; an
    /// idempotent write with no prior in-flight change confirms normally.
    superseding: bool,
    /// Whether any poll since dispatch differed from the baseline.
    saw_change: bool,
    sent: f64,
    /// Dispatch id: an ERR result only invalidates the entry it created.
    id: u64,
}

/// Which overlay currently owns the keyboard.
pub enum Mode {
    Normal,
    Help,
    Menu,
    /// Waiting for y/N on a destructive command.
    Confirm(String),
    /// Editing a new value for a writable variable.
    SetVar {
        name: String,
        buffer: String,
    },
}

/// What the currently selected menu row does when activated.
pub enum MenuAction {
    Cmd(String),
    Set(String),
}

/// Commands that can cut output power or shut things down get a
/// confirmation popup before being sent.
pub fn is_dangerous(cmd: &str) -> bool {
    cmd.starts_with("shutdown") || cmd.starts_with("load.off") || cmd == "driver.killpower"
}

/// The ups.beeper.status value a beeper command is expected to produce.
fn beeper_intent(cmd: &str) -> Option<&'static str> {
    match cmd {
        "beeper.enable" | "beeper.on" => Some("enabled"),
        "beeper.disable" | "beeper.off" => Some("disabled"),
        "beeper.mute" => Some("muted"),
        _ => None,
    }
}

/// Value comparison for confirming in-flight writes: exact match, or
/// numeric equality so driver reformatting ("1.5" → "1.50") still confirms.
fn values_match(device: &str, expected: &str) -> bool {
    let (d, e) = (device.trim(), expected.trim());
    if d == e {
        return true;
    }
    match (d.parse::<f64>(), e.parse::<f64>()) {
        (Ok(a), Ok(b)) => (a - b).abs() < 1e-9,
        _ => false,
    }
}

pub struct App {
    pub ups: String,
    pub host: String,
    pub port: u16,
    pub vars: BTreeMap<String, String>,
    pub charge: VecDeque<(f64, f64)>,
    pub volt_in: VecDeque<(f64, f64)>,
    pub volt_out: VecDeque<(f64, f64)>,
    pub start: Instant,
    pub connected: bool,
    pub last_error: Option<String>,
    pub log: VecDeque<String>,
    pub table_state: TableState,
    /// Clickable button hitboxes, rebuilt every frame: (area, instant command).
    pub buttons: Vec<(Rect, String)>,
    pub mode: Mode,
    /// Instant commands supported by the device: (name, description).
    pub cmds: Vec<(String, String)>,
    /// True once the worker has fetched the command list from `upsd`.
    pub cmds_loaded: bool,
    /// Writable variable names; listed in the menu after the commands.
    pub rw: Vec<String>,
    pub menu_state: ListState,
    /// Basic mode: only the summary panel, no charts or variable table.
    pub basic: bool,
    /// In-flight writes by variable name. Some firmwares (CyberPower)
    /// refresh status vars only every ~12 s, so decisions and display would
    /// otherwise run against stale state — e.g. consecutive beeper toggles
    /// repeating the same command, or the value editor prefilling a
    /// just-changed variable with its old value.
    pending: HashMap<String, PendingWrite>,
    next_write_id: u64,
}

impl App {
    pub fn new(ups: String, host: String, port: u16) -> Self {
        Self {
            ups,
            host,
            port,
            vars: BTreeMap::new(),
            charge: VecDeque::new(),
            volt_in: VecDeque::new(),
            volt_out: VecDeque::new(),
            start: Instant::now(),
            connected: false,
            last_error: None,
            log: VecDeque::new(),
            table_state: TableState::default(),
            buttons: Vec::new(),
            mode: Mode::Normal,
            cmds: Vec::new(),
            cmds_loaded: false,
            rw: Vec::new(),
            menu_state: ListState::default(),
            basic: false,
            pending: HashMap::new(),
            next_write_id: 0,
        }
    }

    pub fn now(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    pub fn apply(&mut self, u: Update) {
        match u {
            Update::Vars(v) => {
                self.connected = true;
                self.last_error = None;
                let t = self.now();
                if let Some(c) = get_f(&v, "battery.charge") {
                    push(&mut self.charge, t, c);
                }
                if let Some(x) = get_f(&v, "input.voltage") {
                    push(&mut self.volt_in, t, x);
                }
                if let Some(x) = get_f(&v, "output.voltage") {
                    push(&mut self.volt_out, t, x);
                }
                self.vars = v;
                // Keep the table cursor in bounds if the variable set shrank.
                if let Some(i) = self.table_state.selected() {
                    if i >= self.vars.len() {
                        self.table_state.select(self.vars.len().checked_sub(1));
                    }
                }
                self.sweep_pending();
            }
            Update::Cmds(c) => {
                self.cmds = c;
                self.cmds_loaded = true;
                if self.menu_state.selected().is_none() && self.menu_len() > 0 {
                    self.menu_state.select(Some(0));
                }
            }
            Update::Rw(r) => {
                self.rw = r;
                if self.menu_state.selected().is_none() && self.menu_len() > 0 {
                    self.menu_state.select(Some(0));
                }
            }
            Update::Error(e) => {
                self.connected = false;
                if self.last_error.as_deref() != Some(e.as_str()) {
                    let msg = format!("poll error: {e}");
                    self.note(msg);
                }
                self.last_error = Some(e);
                // The timeout must advance during outages too, not only on
                // successful polls.
                self.sweep_pending();
            }
            Update::Note(msg) => self.note(msg),
            Update::CmdResult { work, result } => {
                // A failed command invalidates its own overlay entry — and
                // only its own: a newer write to the same variable (even
                // with the same value) carries a different dispatch id and
                // must survive an older command's failure.
                if result.starts_with("ERR") {
                    if let Some(key) = work.overlay_key() {
                        if self.pending.get(key).is_some_and(|pw| pw.id == work.id()) {
                            self.pending.remove(key);
                        }
                    }
                }
                self.note(format!("{} → {result}", work.label()));
            }
        }
    }

    /// Raw device telemetry as a number (charts, gauges, trend). Never
    /// overlay-aware: history and predictions must reflect the device.
    pub fn f(&self, key: &str) -> Option<f64> {
        get_f(&self.vars, key)
    }

    /// Canonical display value: trimmed and overlay-aware, "–" when the
    /// variable is absent. Every UI read goes through this or
    /// [`Self::display_val`] so no site can show stale or padded data.
    pub fn s(&self, key: &str) -> String {
        self.current_val(key)
            .map(|(v, _)| v)
            .unwrap_or_else(|| "–".into())
    }

    /// Like [`Self::s`], with " (pending…)" appended while an in-flight
    /// write awaits device confirmation.
    pub fn display_val(&self, key: &str) -> String {
        match self.current_val(key) {
            Some((v, true)) => format!("{v} (pending…)"),
            Some((v, false)) => v,
            None => "–".into(),
        }
    }

    pub fn status(&self) -> &str {
        self.vars
            .get("ups.status")
            .map(|s| s.as_str())
            .unwrap_or("")
    }

    pub fn on_battery(&self) -> bool {
        self.status().split_whitespace().any(|t| t == "OB")
    }

    pub fn note(&mut self, msg: impl Into<String>) {
        // '+' marks these as elapsed-since-start, not wall-clock times.
        let t = self.now() as u64;
        self.log.push_back(format!(
            "[+{:02}:{:02}:{:02}] {}",
            t / 3600,
            t / 60 % 60,
            t % 60,
            msg.into()
        ));
        while self.log.len() > 100 {
            self.log.pop_front();
        }
    }

    pub fn scroll(&mut self, delta: i64) {
        let len = self.vars.len();
        if len == 0 {
            return;
        }
        let cur = self.table_state.selected().unwrap_or(0) as i64;
        // saturating_add so g/G can be sent as i64::MIN / i64::MAX deltas.
        let next = cur.saturating_add(delta).clamp(0, len as i64 - 1) as usize;
        self.table_state.select(Some(next));
    }

    /// Menu rows: instant commands first, then writable variables.
    pub fn menu_len(&self) -> usize {
        self.cmds.len() + self.rw.len()
    }

    pub fn menu_scroll(&mut self, delta: i64) {
        let len = self.menu_len();
        if len == 0 {
            return;
        }
        let cur = self.menu_state.selected().unwrap_or(0) as i64;
        let next = cur.saturating_add(delta).clamp(0, len as i64 - 1) as usize;
        self.menu_state.select(Some(next));
    }

    /// Record an in-flight write so decisions and display can use the
    /// expected value until the device confirms it. Returns the dispatch
    /// id to carry in the [`WorkerCmd`].
    pub fn pending_set(&mut self, name: String, expected: String) -> u64 {
        self.next_write_id += 1;
        let id = self.next_write_id;
        let superseding = self.pending.contains_key(&name);
        let pw = PendingWrite {
            expected,
            baseline: self.vars.get(&name).map(|v| v.trim().to_string()),
            superseding,
            saw_change: false,
            sent: self.now(),
            id,
        };
        self.pending.insert(name, pw);
        id
    }

    /// Record the expected effect of an instant command (menu-dispatched
    /// beeper commands must feed the overlay just like the `b` toggle).
    /// Returns the dispatch id, or 0 if the command has no known effect.
    pub fn record_cmd_intent(&mut self, cmd: &str) -> u64 {
        let intent = if cmd == "beeper.toggle" {
            // Toggle has no fixed target state: compute it like the b key.
            Some(if self.beeper_enabled() {
                "disabled"
            } else {
                "enabled"
            })
        } else {
            beeper_intent(cmd)
        };
        match intent {
            Some(v) => self.pending_set("ups.beeper.status".into(), v.into()),
            None => 0,
        }
    }

    /// Current value of a variable, preferring an in-flight write.
    /// The bool is true while the value is pending device confirmation.
    pub fn current_val(&self, name: &str) -> Option<(String, bool)> {
        if let Some(pw) = self.pending.get(name) {
            return Some((pw.expected.clone(), true));
        }
        // Trim: some firmwares pad string values with trailing whitespace.
        self.vars.get(name).map(|v| (v.trim().to_string(), false))
    }

    /// Drop in-flight writes once the device confirms them, or give up
    /// after 30 s if it never does.
    fn sweep_pending(&mut self) {
        let now = self.now();
        let vars = &self.vars;
        self.pending.retain(|name, pw| {
            if now - pw.sent > 30.0 {
                return false;
            }
            let Some(cur) = vars.get(name) else {
                return true;
            };
            if !pw.baseline.as_deref().is_some_and(|b| values_match(cur, b)) {
                pw.saw_change = true;
            }
            // A poll equal to the expectation only confirms if it cannot be
            // the stale pre-command value: either the expectation differs
            // from the dispatch-time baseline, no earlier write was in flight
            // (so an idempotent write confirms immediately), or the value has
            // visibly changed at least once since dispatch (the A→B→A case).
            let ambiguous = pw.superseding
                && pw
                    .baseline
                    .as_deref()
                    .is_some_and(|b| values_match(b, &pw.expected));
            let confirmed = values_match(cur, &pw.expected) && (!ambiguous || pw.saw_change);
            !confirmed
        });
    }

    fn beeper_enabled(&self) -> bool {
        self.current_val("ups.beeper.status")
            .is_some_and(|(v, _)| v == "enabled")
    }

    /// Pick the beeper toggle command from the current (overlay-aware)
    /// state and record its intent. Returns (command, dispatch id).
    pub fn beeper_toggle_cmd(&mut self) -> (&'static str, u64) {
        let cmd = if self.beeper_enabled() {
            "beeper.disable"
        } else {
            "beeper.enable"
        };
        (cmd, self.record_cmd_intent(cmd))
    }

    pub fn selected_action(&self) -> Option<MenuAction> {
        let i = self.menu_state.selected()?;
        if let Some((name, _)) = self.cmds.get(i) {
            return Some(MenuAction::Cmd(name.clone()));
        }
        self.rw
            .get(i - self.cmds.len())
            .map(|name| MenuAction::Set(name.clone()))
    }

    /// Charge slope in %/s from a least-squares fit over the last 5 minutes.
    fn charge_slope(&self) -> Option<f64> {
        let now = self.now();
        let mut count = 0usize;
        let mut first_t = 0.0;
        let mut last_t = 0.0;
        let mut sum_x = 0.0;
        let mut sum_y = 0.0;
        for &(t, y) in self.charge.iter().filter(|(t, _)| now - t <= 300.0) {
            if count == 0 {
                first_t = t;
            }
            last_t = t;
            sum_x += t;
            sum_y += y;
            count += 1;
        }
        if count < 5 || last_t - first_t < 60.0 {
            return None;
        }
        let n = count as f64;
        let mx = sum_x / n;
        let my = sum_y / n;
        let mut cov = 0.0;
        let mut var = 0.0;
        for &(t, y) in self.charge.iter().filter(|(t, _)| now - t <= 300.0) {
            let dx = t - mx;
            cov += dx * (y - my);
            var += dx * dx;
        }
        (var > 0.0).then(|| cov / var)
    }

    /// Trend-based prediction from observed charge slope, e.g.
    /// "~34m 10s to 20% cutoff" on battery, "~1h 05m to full" while charging.
    pub fn trend_eta(&self) -> Option<String> {
        let slope = self.charge_slope()?;
        let charge = self.f("battery.charge")?;
        if self.on_battery() && slope < -1e-4 {
            let low = self.f("battery.charge.low").unwrap_or(20.0);
            if charge <= low {
                return Some("below cutoff".into());
            }
            Some(format!(
                "~{} to {low:.0}% cutoff",
                fmt_dur((charge - low) / -slope)
            ))
        } else if slope > 1e-4 && charge < 100.0 {
            Some(format!("~{} to full", fmt_dur((100.0 - charge) / slope)))
        } else {
            None
        }
    }
}

fn get_f(m: &BTreeMap<String, String>, k: &str) -> Option<f64> {
    m.get(k)?.trim().parse().ok()
}

fn push(dq: &mut VecDeque<(f64, f64)>, t: f64, v: f64) {
    dq.push_back((t, v));
    while dq.front().is_some_and(|(ft, _)| t - ft > HIST_SECS + 60.0) {
        dq.pop_front();
    }
}

pub fn fmt_dur(secs: f64) -> String {
    if !secs.is_finite() {
        return "0m 00s".into();
    }
    let s = secs.max(0.0) as u64;
    if s >= 3600 {
        format!("{}h {:02}m", s / 3600, s / 60 % 60)
    } else {
        format!("{}m {:02}s", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_dur_ranges() {
        assert_eq!(fmt_dur(0.0), "0m 00s");
        assert_eq!(fmt_dur(59.0), "0m 59s");
        assert_eq!(fmt_dur(2040.0), "34m 00s");
        assert_eq!(fmt_dur(3600.0), "1h 00m");
        assert_eq!(fmt_dur(3900.0), "1h 05m");
        // Negative, NaN, and infinity must not panic or overflow.
        assert_eq!(fmt_dur(-5.0), "0m 00s");
        assert_eq!(fmt_dur(f64::NAN), "0m 00s");
        assert_eq!(fmt_dur(f64::INFINITY), "0m 00s");
    }

    #[test]
    fn dangerous_commands() {
        assert!(is_dangerous("shutdown.default"));
        assert!(is_dangerous("shutdown.return"));
        assert!(is_dangerous("load.off"));
        assert!(is_dangerous("load.off.delay"));
        assert!(is_dangerous("driver.killpower"));
        assert!(!is_dangerous("load.on"));
        assert!(!is_dangerous("beeper.disable"));
        assert!(!is_dangerous("test.battery.start.deep"));
    }

    fn app_with(status: &str, charge: f64, history: &[(f64, f64)]) -> App {
        let mut app = App::new("ups".into(), "localhost".into(), 3493);
        app.vars.insert("ups.status".into(), status.into());
        app.vars
            .insert("battery.charge".into(), format!("{charge}"));
        app.vars.insert("battery.charge.low".into(), "20".into());
        for &(t, v) in history {
            app.charge.push_back((t, v));
        }
        app
    }

    #[test]
    fn trend_discharging_predicts_cutoff() {
        // 0.1 %/s discharge: 62% -> 50% over 120s; 50% to the 20% cutoff = 300s.
        let hist = [
            (0.0, 62.0),
            (30.0, 59.0),
            (60.0, 56.0),
            (90.0, 53.0),
            (120.0, 50.0),
        ];
        let app = app_with("OB DISCHRG", 50.0, &hist);
        let eta = app.trend_eta().expect("slope should produce a prediction");
        assert!(eta.contains("5m 00s"), "got: {eta}");
        assert!(eta.contains("cutoff"), "got: {eta}");
    }

    #[test]
    fn trend_charging_predicts_full() {
        // 0.1 %/s charge: 50% to 100% = 500s = 8m 20s.
        let hist = [
            (0.0, 38.0),
            (30.0, 41.0),
            (60.0, 44.0),
            (90.0, 47.0),
            (120.0, 50.0),
        ];
        let app = app_with("OL CHRG", 50.0, &hist);
        let eta = app.trend_eta().expect("slope should produce a prediction");
        assert!(eta.contains("8m 20s"), "got: {eta}");
        assert!(eta.contains("full"), "got: {eta}");
    }

    #[test]
    fn trend_needs_enough_history() {
        // Too few samples.
        let app = app_with("OB", 50.0, &[(0.0, 51.0), (30.0, 50.0)]);
        assert!(app.trend_eta().is_none());
        // Enough samples but too short a time span.
        let hist = [
            (0.0, 55.0),
            (5.0, 54.0),
            (10.0, 53.0),
            (15.0, 52.0),
            (20.0, 51.0),
        ];
        let app = app_with("OB", 51.0, &hist);
        assert!(app.trend_eta().is_none());
    }

    #[test]
    fn trend_flat_is_none() {
        let hist = [
            (0.0, 50.0),
            (30.0, 50.0),
            (60.0, 50.0),
            (90.0, 50.0),
            (120.0, 50.0),
        ];
        let app = app_with("OL CHRG", 50.0, &hist);
        assert!(app.trend_eta().is_none());
    }

    #[test]
    fn scroll_clamps_and_jumps() {
        let mut app = App::new("ups".into(), "localhost".into(), 3493);
        for i in 0..10 {
            app.vars.insert(format!("var{i:02}"), "x".into());
        }
        app.scroll(1);
        assert_eq!(app.table_state.selected(), Some(1));
        app.scroll(i64::MAX); // vim G
        assert_eq!(app.table_state.selected(), Some(9));
        app.scroll(i64::MIN); // vim g
        assert_eq!(app.table_state.selected(), Some(0));
        app.scroll(-1); // already at top: stays clamped
        assert_eq!(app.table_state.selected(), Some(0));
    }

    #[test]
    fn pending_overlay_lifecycle() {
        let mut app = App::new("ups".into(), "localhost".into(), 3493);
        app.vars.insert("input.transfer.low".into(), "160".into());
        assert_eq!(
            app.current_val("input.transfer.low"),
            Some(("160".into(), false))
        );
        // Dispatching a SET overlays the expected value, marked pending.
        app.pending_set("input.transfer.low".into(), "155".into());
        assert_eq!(
            app.current_val("input.transfer.low"),
            Some(("155".into(), true))
        );
        // A poll still reporting the stale value keeps the overlay...
        let mut v = BTreeMap::new();
        v.insert("input.transfer.low".to_string(), "160".to_string());
        app.apply(Update::Vars(v));
        assert_eq!(
            app.current_val("input.transfer.low"),
            Some(("155".into(), true))
        );
        // ...and a poll confirming it clears the overlay.
        let mut v = BTreeMap::new();
        v.insert("input.transfer.low".to_string(), "155".to_string());
        app.apply(Update::Vars(v));
        assert_eq!(
            app.current_val("input.transfer.low"),
            Some(("155".into(), false))
        );
    }

    #[test]
    fn pending_overlay_cleared_on_set_error() {
        let mut app = App::new("ups".into(), "localhost".into(), 3493);
        app.vars.insert("input.transfer.low".into(), "160".into());
        let id = app.pending_set("input.transfer.low".into(), "155".into());
        app.apply(Update::CmdResult {
            work: WorkerCmd::Set {
                name: "input.transfer.low".into(),
                value: "155".into(),
                id,
            },
            result: "ERR ACCESS-DENIED".into(),
        });
        // Failed SET: fall back to the device-reported value.
        assert_eq!(
            app.current_val("input.transfer.low"),
            Some(("160".into(), false))
        );
    }

    // No separate Vars-arm timeout test: the timeout logic is covered by
    // pending_times_out_during_outage, and the Vars-arm sweep call site is
    // covered by the confirmation-clearing tests above and below.

    #[test]
    fn superseding_write_survives_older_error() {
        let mut app = App::new("ups".into(), "localhost".into(), 3493);
        app.vars
            .insert("ups.beeper.status".into(), "enabled".into());
        let (cmd1, id1) = app.beeper_toggle_cmd(); // → beeper.disable, pending "disabled"
        let _ = app.beeper_toggle_cmd(); // → beeper.enable, pending "enabled"
                                         // The *older* command fails after the newer one was dispatched:
                                         // the newer optimistic state must survive.
        app.apply(Update::CmdResult {
            work: WorkerCmd::Inst {
                cmd: cmd1.into(),
                id: id1,
            },
            result: "ERR DRIVER-NOT-CONNECTED".into(),
        });
        assert_eq!(
            app.current_val("ups.beeper.status"),
            Some(("enabled".into(), true))
        );
    }

    #[test]
    fn idempotent_write_confirms_without_timeout() {
        let mut app = App::new("ups".into(), "localhost".into(), 3493);
        app.vars
            .insert("ups.beeper.status".into(), "enabled".into());
        // Single idempotent command (no prior write in flight): next poll
        // reporting "enabled" should confirm immediately, not wait 30 s.
        app.record_cmd_intent("beeper.enable");
        let mut v = BTreeMap::new();
        v.insert("ups.beeper.status".to_string(), "enabled".to_string());
        app.apply(Update::Vars(v));
        assert_eq!(
            app.current_val("ups.beeper.status"),
            Some(("enabled".into(), false))
        );
    }

    #[test]
    fn superseding_roundtrip_waits_for_change() {
        let mut app = App::new("ups".into(), "localhost".into(), 3493);
        app.vars
            .insert("ups.beeper.status".into(), "enabled".into());
        app.beeper_toggle_cmd(); // → disabled
        app.beeper_toggle_cmd(); // → enabled (superseding A→B→A)
                                 // A stale poll still reading "enabled" must not prematurely confirm.
        let mut v = BTreeMap::new();
        v.insert("ups.beeper.status".to_string(), "enabled".to_string());
        app.apply(Update::Vars(v));
        assert_eq!(
            app.current_val("ups.beeper.status"),
            Some(("enabled".into(), true))
        );
        // Once the intermediate "disabled" state is observed, a subsequent
        // "enabled" poll confirms the roundtrip.
        let mut v = BTreeMap::new();
        v.insert("ups.beeper.status".to_string(), "disabled".to_string());
        app.apply(Update::Vars(v));
        assert_eq!(
            app.current_val("ups.beeper.status"),
            Some(("enabled".into(), true))
        );
        let mut v = BTreeMap::new();
        v.insert("ups.beeper.status".to_string(), "enabled".to_string());
        app.apply(Update::Vars(v));
        assert_eq!(
            app.current_val("ups.beeper.status"),
            Some(("enabled".into(), false))
        );
    }

    #[test]
    fn menu_beeper_command_feeds_overlay() {
        let mut app = App::new("ups".into(), "localhost".into(), 3493);
        app.vars
            .insert("ups.beeper.status".into(), "enabled".into());
        // Explicit menu command, not the `b` toggle.
        app.record_cmd_intent("beeper.disable");
        assert_eq!(
            app.current_val("ups.beeper.status"),
            Some(("disabled".into(), true))
        );
        // A `b` press right after must resolve against the intent, not the
        // stale device state — enable, not a repeated disable.
        assert_eq!(app.beeper_toggle_cmd().0, "beeper.enable");
        // Commands without a known effect record nothing.
        let mut app2 = App::new("ups".into(), "localhost".into(), 3493);
        app2.record_cmd_intent("test.battery.start.quick");
        assert!(app2.pending.is_empty());
    }

    #[test]
    fn confirmation_accepts_numeric_reformatting() {
        let mut app = App::new("ups".into(), "localhost".into(), 3493);
        app.pending_set("input.transfer.low".into(), "1.5".into());
        // Driver reports the value normalized: still a confirmation.
        let mut v = BTreeMap::new();
        v.insert("input.transfer.low".to_string(), "1.50".to_string());
        app.apply(Update::Vars(v));
        assert_eq!(
            app.current_val("input.transfer.low"),
            Some(("1.50".into(), false))
        );
    }

    #[test]
    fn pending_times_out_during_outage() {
        let mut app = App::new("ups".into(), "localhost".into(), 3493);
        app.pending.insert(
            "input.transfer.low".into(),
            PendingWrite {
                expected: "155".into(),
                baseline: None,
                superseding: false,
                saw_change: false,
                sent: -40.0,
                id: 1,
            },
        );
        // No successful poll — only a connection error — yet the stale
        // pending entry must still expire.
        app.apply(Update::Error("connect refused".into()));
        assert!(app.pending.is_empty());
    }

    #[test]
    fn current_val_trims_padded_device_values() {
        let mut app = App::new("ups".into(), "localhost".into(), 3493);
        app.vars
            .insert("ups.beeper.status".into(), "enabled ".into());
        assert_eq!(
            app.current_val("ups.beeper.status"),
            Some(("enabled".into(), false))
        );
    }

    #[test]
    fn beeper_toggle_alternates_despite_stale_status() {
        let mut app = App::new("ups".into(), "localhost".into(), 3493);
        // Trailing space: this firmware pads some string values.
        app.vars
            .insert("ups.beeper.status".into(), "enabled ".into());
        assert_eq!(app.beeper_toggle_cmd().0, "beeper.disable");
        // Device status is still stale "enabled"; consecutive toggles must
        // alternate off the optimistic state, not repeat beeper.disable.
        assert_eq!(app.beeper_toggle_cmd().0, "beeper.enable");
        assert_eq!(app.beeper_toggle_cmd().0, "beeper.disable");
        // A poll confirming the expected state clears the optimism...
        let mut v = BTreeMap::new();
        v.insert("ups.beeper.status".to_string(), "disabled".to_string());
        app.apply(Update::Vars(v));
        // ...and the next toggle resolves from the device again.
        assert_eq!(app.beeper_toggle_cmd().0, "beeper.enable");
    }

    #[test]
    fn beeper_pending_cleared_on_command_error() {
        let mut app = App::new("ups".into(), "localhost".into(), 3493);
        app.vars
            .insert("ups.beeper.status".into(), "enabled".into());
        let (cmd, id) = app.beeper_toggle_cmd();
        assert_eq!(cmd, "beeper.disable");
        app.apply(Update::CmdResult {
            work: WorkerCmd::Inst {
                cmd: cmd.into(),
                id,
            },
            result: "ERR ACCESS-DENIED".into(),
        });
        // The command failed, so the device state is unchanged: resolve from
        // the (still "enabled") reported status, not the failed intent.
        assert_eq!(app.beeper_toggle_cmd().0, "beeper.disable");
    }

    #[test]
    fn menu_action_indexing() {
        let mut app = App::new("ups".into(), "localhost".into(), 3493);
        app.cmds = vec![
            ("beeper.enable".into(), String::new()),
            ("beeper.disable".into(), String::new()),
        ];
        app.rw = vec!["input.transfer.low".into()];
        assert_eq!(app.menu_len(), 3);
        app.menu_state.select(Some(1));
        assert!(matches!(app.selected_action(), Some(MenuAction::Cmd(c)) if c == "beeper.disable"));
        app.menu_state.select(Some(2));
        assert!(
            matches!(app.selected_action(), Some(MenuAction::Set(n)) if n == "input.transfer.low")
        );
        app.menu_state.select(Some(3));
        assert!(app.selected_action().is_none());
        // menu_scroll must clamp within the combined command+rw range.
        app.menu_scroll(i64::MAX);
        assert_eq!(app.menu_state.selected(), Some(2));
    }

    #[test]
    fn on_battery_token_match() {
        // "OB" must match as a whole token, not as a substring.
        let app = app_with("OB DISCHRG", 50.0, &[]);
        assert!(app.on_battery());
        let app = app_with("OL CHRG", 50.0, &[]);
        assert!(!app.on_battery());
    }
}
