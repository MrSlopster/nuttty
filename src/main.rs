// nuttty — a btm-inspired TUI dashboard for Network UPS Tools (NUT)
// Copyright (C) 2026
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <https://www.gnu.org/licenses/>.

mod app;
mod nut;
mod ui;

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use app::{App, MenuAction, Mode, Update, WorkerCmd};
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
    MouseButton, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::Position;
use ratatui::DefaultTerminal;

const USAGE: &str = "\
nuttty — a TUI dashboard for Network UPS Tools

USAGE: nuttty [OPTIONS] [UPS[@HOST[:PORT]]]

Defaults to the first UPS reported by upsd on localhost:3493.

OPTIONS:
  --user USER       NUT username for instant commands (env NUTTTY_USER / NUT_USER)
  --password PASS   NUT password (env NUTTTY_PASSWORD / NUT_PASSWORD;
                    prefer env or config: argv is visible in process lists)
  --interval MS     poll interval in milliseconds (default 2000)
  -b, --basic       summary panel only, no charts or variable table
  --once            print all UPS variables and exit
  -h, --help        show this help

CONFIG: $XDG_CONFIG_HOME/nuttty/config.toml, key = \"value\" lines
(ups, host, port, user, password, interval).
Precedence: command line > environment > config file.

KEYS: q quit · ? help · m command menu · t/d/s battery tests · b beeper
      arrows or j/k/g/G scroll · mouse clicks buttons
";

struct Config {
    ups: Option<String>,
    host: String,
    port: u16,
    user: Option<String>,
    pass: Option<String>,
    interval_ms: u64,
    once: bool,
    basic: bool,
}

/// $XDG_CONFIG_HOME/nuttty/config.toml, falling back to ~/.config per the
/// XDG base directory spec (which says a relative XDG_CONFIG_HOME is invalid
/// and must be ignored).
fn config_path() -> Option<std::path::PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))
        .map(|d| d.join("nuttty").join("config.toml"))
}

/// Parse a quoted config value starting after the opening `"`. Supports `\"`
/// and `\\` escapes; rejects unclosed quotes and non-comment trailing text.
fn parse_quoted(rest: &str) -> Result<String> {
    let mut out = String::with_capacity(rest.len());
    let mut chars = rest.chars();
    let mut esc = false;
    while let Some(c) = chars.next() {
        if esc {
            out.push(c);
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == '"' {
            let tail = chars.as_str().trim();
            if !tail.is_empty() && !tail.starts_with('#') {
                bail!("unexpected trailing text after closing quote");
            }
            return Ok(out);
        } else {
            out.push(c);
        }
    }
    bail!("unclosed quote")
}

/// Parse config text: flat TOML-style `key = "value"` lines. `origin` is
/// only used to prefix error messages (the file path in real use).
fn parse_config(text: &str, origin: &str, cfg: &mut Config) -> Result<()> {
    for (no, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            bail!("{origin}:{}: expected `key = value`", no + 1);
        };
        // Quoted values keep everything up to the closing quote (so '#' is
        // literal inside quotes); unquoted values stop at an inline comment.
        let v = v.trim();
        let owned;
        let v = if let Some(rest) = v.strip_prefix('"') {
            owned = parse_quoted(rest).map_err(|e| anyhow::anyhow!("{origin}:{}: {e}", no + 1))?;
            owned.as_str()
        } else {
            v.split_once('#').map_or(v, |(x, _)| x).trim_end()
        };
        match k.trim() {
            "ups" => cfg.ups = (!v.is_empty()).then(|| v.into()),
            "host" => {
                if v.is_empty() {
                    bail!("{origin}:{}: host cannot be empty", no + 1);
                }
                cfg.host = v.into();
            }
            "port" => {
                cfg.port = v
                    .parse()
                    .with_context(|| format!("{origin}:{}: bad port", no + 1))?;
            }
            "user" => cfg.user = Some(v.into()),
            "password" => cfg.pass = Some(v.into()),
            "interval" => {
                cfg.interval_ms = v.parse().with_context(|| {
                    format!("{origin}:{}: interval must be milliseconds", no + 1)
                })?;
            }
            other => bail!("{origin}:{}: unknown key '{other}'", no + 1),
        }
    }
    Ok(())
}

fn load_config_file(cfg: &mut Config) -> Result<()> {
    let Some(path) = config_path() else {
        return Ok(());
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).context(format!("reading {}", path.display())),
    };
    parse_config(&text, &path.display().to_string(), cfg)
}

/// Parse a positional `UPS[@HOST[:PORT]]` argument into the config.
/// Supports bracketed IPv6 literals (`[::1]:3493`, `[::1]`) and bare IPv6 (`::1`).
fn apply_spec(cfg: &mut Config, spec: &str) -> Result<()> {
    let (ups, hostpart) = match spec.split_once('@') {
        Some((u, h)) => (u, Some(h)),
        None => (spec, None),
    };
    if !ups.is_empty() {
        cfg.ups = Some(ups.to_string());
    }
    if let Some(h) = hostpart {
        if let Some(rest) = h.strip_prefix('[') {
            let (host, tail) = rest.split_once(']').context("unclosed '[' in host")?;
            cfg.host = host.to_string();
            if let Some(port) = tail.strip_prefix(':') {
                cfg.port = port.parse().context("bad port")?;
            } else if !tail.is_empty() {
                bail!("unexpected text after ']' in host");
            }
        } else if h.matches(':').count() == 1 {
            let (host, port) = h.split_once(':').unwrap();
            cfg.host = host.to_string();
            cfg.port = port.parse().context("bad port")?;
        } else {
            cfg.host = h.to_string();
        }
    }
    Ok(())
}

fn parse_args() -> Result<Config> {
    let mut cfg = Config {
        ups: None,
        host: "localhost".into(),
        port: 3493,
        user: None,
        pass: None,
        interval_ms: 2000,
        once: false,
        basic: false,
    };
    // Precedence: command line > environment > config file > defaults.
    load_config_file(&mut cfg)?;
    // A defined-but-empty env var must not clobber a config-file value.
    let env_nonempty = |names: [&str; 2]| {
        names
            .iter()
            .find_map(|n| std::env::var(n).ok().filter(|s| !s.is_empty()))
    };
    if let Some(u) = env_nonempty(["NUTTTY_USER", "NUT_USER"]) {
        cfg.user = Some(u);
    }
    if let Some(p) = env_nonempty(["NUTTTY_PASSWORD", "NUT_PASSWORD"]) {
        cfg.pass = Some(p);
    }
    // args_os: a non-UTF-8 argument must not panic us out of the process.
    let mut args = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned());
    while let Some(a) = args.next() {
        match a.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "--once" => cfg.once = true,
            "-b" | "--basic" => cfg.basic = true,
            "--user" => cfg.user = Some(args.next().context("--user needs a value")?),
            "--password" => cfg.pass = Some(args.next().context("--password needs a value")?),
            "--interval" => {
                cfg.interval_ms = args
                    .next()
                    .context("--interval needs a value")?
                    .parse()
                    .context("--interval must be milliseconds")?;
            }
            s if s.starts_with('-') => bail!("unknown option '{s}', see --help"),
            spec => apply_spec(&mut cfg, spec)?,
        }
    }
    Ok(cfg)
}

fn main() -> Result<()> {
    let cfg = parse_args()?;
    let mut client = nut::NutClient::new(&cfg.host, cfg.port);
    let ups = match &cfg.ups {
        Some(u) => u.clone(),
        None => client
            .list_ups()
            .context("cannot list UPSes on server")?
            .into_iter()
            .next()
            .map(|(name, _)| name)
            .context("upsd reports no UPS configured")?,
    };

    if cfg.once {
        use std::io::Write;
        let mut out = std::io::stdout().lock();
        for (k, v) in client.list_vars(&ups)? {
            // Exit quietly instead of panicking when piped into `head` etc.
            if writeln!(out, "{k}: {v}").is_err() {
                break;
            }
        }
        return Ok(());
    }

    let (update_tx, update_rx) = mpsc::channel::<Update>();
    let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCmd>();
    {
        let wcfg = WorkerCfg {
            ups: ups.clone(),
            host: cfg.host.clone(),
            port: cfg.port,
            user: cfg.user.clone(),
            pass: cfg.pass.clone(),
            interval: Duration::from_millis(cfg.interval_ms.max(250)),
        };
        thread::spawn(move || worker(client, wcfg, update_tx, cmd_rx));
    }

    // Restores the terminal on every exit path, including panics — ratatui's
    // own panic hook undoes raw mode but not our explicit mouse capture.
    struct TerminalGuard;
    impl Drop for TerminalGuard {
        fn drop(&mut self) {
            let _ = execute!(std::io::stdout(), DisableMouseCapture);
            ratatui::restore();
        }
    }

    let mut terminal = ratatui::init();
    let _guard = TerminalGuard;
    let _ = execute!(std::io::stdout(), EnableMouseCapture);
    let mut app = App::new(ups, cfg.host, cfg.port);
    app.basic = cfg.basic;
    run(&mut terminal, &mut app, update_rx, cmd_tx)
}

struct WorkerCfg {
    ups: String,
    host: String,
    port: u16,
    user: Option<String>,
    pass: Option<String>,
    interval: Duration,
}

fn worker(
    mut client: nut::NutClient,
    cfg: WorkerCfg,
    tx: mpsc::Sender<Update>,
    rx: mpsc::Receiver<WorkerCmd>,
) {
    let mut cmds_sent = false;
    let mut rw_sent = false;
    let mut rw_err_logged = false;
    loop {
        let update = match client.list_vars(&cfg.ups) {
            Ok(v) => Update::Vars(v),
            Err(e) => Update::Error(e.to_string()),
        };
        let polled_ok = matches!(update, Update::Vars(_));
        if tx.send(update).is_err() {
            return; // UI is gone
        }
        // The supported command set and writable-variable list are static
        // per device: fetch them once, after a successful poll proves the
        // connection works, retrying independently if either fails.
        if polled_ok && !cmds_sent {
            if let Ok(cmds) = client.list_cmds(&cfg.ups) {
                cmds_sent = true;
                if tx.send(Update::Cmds(cmds)).is_err() {
                    return;
                }
            }
        }
        if polled_ok && cmds_sent && !rw_sent {
            match client.list_rw(&cfg.ups) {
                Ok(rw) => {
                    rw_sent = true;
                    if tx.send(Update::Rw(rw)).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    // Surface the first RW-listing failure in the log rather
                    // than silently showing a menu with no settings section.
                    if !rw_err_logged {
                        rw_err_logged = true;
                        if tx.send(Update::Note(format!("LIST RW → ERR {e}"))).is_err() {
                            return;
                        }
                    }
                }
            }
        }
        // Pace polling on the command channel so a button press both runs
        // immediately and triggers a fresh poll right after.
        match rx.recv_timeout(cfg.interval) {
            Ok(work) => {
                let result = match (&cfg.user, &cfg.pass) {
                    (Some(u), Some(p)) => match &work {
                        WorkerCmd::Inst { cmd, .. } => {
                            nut::instcmd(&cfg.host, cfg.port, &cfg.ups, cmd, u, p)
                        }
                        WorkerCmd::Set { name, value, .. } => {
                            nut::set_var(&cfg.host, cfg.port, &cfg.ups, name, value, u, p)
                        }
                    }
                    .unwrap_or_else(|e| format!("ERR {e}")),
                    _ => "ERR no credentials — pass --user/--password or set NUTTTY_USER/NUTTTY_PASSWORD".into(),
                };
                if tx.send(Update::CmdResult { work, result }).is_err() {
                    return;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn run(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    update_rx: mpsc::Receiver<Update>,
    cmd_tx: mpsc::Sender<WorkerCmd>,
) -> Result<()> {
    let send_cmd = |app: &mut App, cmd: &str| {
        let (cmd, id) = if cmd == "beeper" {
            app.beeper_toggle_cmd()
        } else {
            // Menu-dispatched commands with a known effect (beeper.*) must
            // feed the overlay too, or a later `b` press resolves stale.
            let id = app.record_cmd_intent(cmd);
            (cmd, id)
        };
        app.note(format!("→ {cmd}"));
        let _ = cmd_tx.send(WorkerCmd::Inst {
            cmd: cmd.to_string(),
            id,
        });
    };
    loop {
        while let Ok(u) = update_rx.try_recv() {
            app.apply(u);
        }
        terminal.draw(|f| ui::draw(f, app))?;
        if !event::poll(Duration::from_millis(200))? {
            continue;
        }
        match event::read()? {
            Event::Key(k) if k.kind == KeyEventKind::Press => {
                if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL) {
                    return Ok(());
                }
                match &mut app.mode {
                    Mode::Help => match k.code {
                        KeyCode::Char('q')
                        | KeyCode::Char('?')
                        | KeyCode::Char('h')
                        | KeyCode::Esc
                        | KeyCode::Enter => {
                            app.mode = Mode::Normal;
                        }
                        _ => {}
                    },
                    Mode::Menu => match k.code {
                        KeyCode::Char('q')
                        | KeyCode::Char('m')
                        | KeyCode::Char('h')
                        | KeyCode::Esc => {
                            app.mode = Mode::Normal;
                        }
                        KeyCode::Char('?') => app.mode = Mode::Help,
                        KeyCode::Up | KeyCode::Char('k') => app.menu_scroll(-1),
                        KeyCode::Down | KeyCode::Char('j') => app.menu_scroll(1),
                        KeyCode::PageUp => app.menu_scroll(-10),
                        KeyCode::PageDown => app.menu_scroll(10),
                        KeyCode::Char('g') => app.menu_scroll(i64::MIN),
                        KeyCode::Char('G') => app.menu_scroll(i64::MAX),
                        KeyCode::Enter | KeyCode::Char('l') => match app.selected_action() {
                            Some(MenuAction::Cmd(cmd)) => {
                                if app::is_dangerous(&cmd) {
                                    app.mode = Mode::Confirm(cmd);
                                } else {
                                    send_cmd(app, &cmd);
                                    app.mode = Mode::Normal;
                                }
                            }
                            Some(MenuAction::Set(name)) => {
                                // Prefill with the current value (preferring
                                // an in-flight write) for editing.
                                let buffer =
                                    app.current_val(&name).map(|(v, _)| v).unwrap_or_default();
                                app.mode = Mode::SetVar { name, buffer };
                            }
                            None => {}
                        },
                        _ => {}
                    },
                    Mode::Confirm(cmd) => match k.code {
                        KeyCode::Char('y') | KeyCode::Char('Y') => {
                            let cmd = std::mem::take(cmd);
                            send_cmd(app, &cmd);
                            app.mode = Mode::Normal;
                        }
                        // Anything else backs out to the menu, not straight
                        // to Normal, so a slip doesn't lose the user's place.
                        _ => app.mode = Mode::Menu,
                    },
                    Mode::SetVar { name, buffer } => match k.code {
                        KeyCode::Esc => app.mode = Mode::Menu,
                        KeyCode::Enter => {
                            if buffer.is_empty() {
                                app.note("empty value — Esc to cancel");
                            } else {
                                let name = std::mem::take(name);
                                let value = std::mem::take(buffer);
                                app.note(format!("→ SET {name}={value}"));
                                let id = app.pending_set(name.clone(), value.clone());
                                let _ = cmd_tx.send(WorkerCmd::Set { name, value, id });
                                app.mode = Mode::Normal;
                            }
                        }
                        KeyCode::Backspace => {
                            buffer.pop();
                        }
                        // Free-text input: RW variables are not all
                        // numeric (ups.id, input.sensitivity=low/...).
                        // The server validates; no cap, no charset gate.
                        KeyCode::Char(c)
                            if !c.is_control() && !k.modifiers.contains(KeyModifiers::CONTROL) =>
                        {
                            buffer.push(c);
                        }
                        _ => {}
                    },
                    Mode::Normal => match k.code {
                        KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                        KeyCode::Char('?') => app.mode = Mode::Help,
                        KeyCode::Char('m') => app.mode = Mode::Menu,
                        KeyCode::Up | KeyCode::Char('k') => app.scroll(-1),
                        KeyCode::Down | KeyCode::Char('j') => app.scroll(1),
                        KeyCode::PageUp => app.scroll(-10),
                        KeyCode::PageDown => app.scroll(10),
                        KeyCode::Char('g') => app.scroll(i64::MIN),
                        KeyCode::Char('G') => app.scroll(i64::MAX),
                        KeyCode::Char(c) => {
                            if let Some((_, _, cmd)) =
                                ui::BUTTONS.iter().find(|(_, key, _)| *key == c)
                            {
                                send_cmd(app, cmd);
                            }
                        }
                        _ => {}
                    },
                }
            }
            // Buttons are only clickable when no popup covers them.
            Event::Mouse(m)
                if matches!(m.kind, MouseEventKind::Down(MouseButton::Left))
                    && matches!(app.mode, Mode::Normal) =>
            {
                let pos = Position::new(m.column, m.row);
                let hit = app
                    .buttons
                    .iter()
                    .find(|(rect, _)| rect.contains(pos))
                    .map(|(_, cmd)| cmd.clone());
                if let Some(cmd) = hit {
                    send_cmd(app, &cmd);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Config {
        Config {
            ups: None,
            host: "localhost".into(),
            port: 3493,
            user: None,
            pass: None,
            interval_ms: 2000,
            once: false,
            basic: false,
        }
    }

    #[test]
    fn config_full_and_comments() {
        let mut cfg = base();
        let text = "\
# leading comment
ups = \"myups\"
host = nut-server
port = 3494 # inline comment
user = \"admin\"
password = \"se#ret\"
interval = 1500

";
        parse_config(text, "test", &mut cfg).unwrap();
        assert_eq!(cfg.ups.as_deref(), Some("myups"));
        assert_eq!(cfg.host, "nut-server");
        assert_eq!(cfg.port, 3494);
        assert_eq!(cfg.user.as_deref(), Some("admin"));
        // '#' inside a quoted value is literal, not a comment.
        assert_eq!(cfg.pass.as_deref(), Some("se#ret"));
        assert_eq!(cfg.interval_ms, 1500);
    }

    #[test]
    fn config_rejects_unknown_key_and_bad_values() {
        let mut cfg = base();
        let err = parse_config("bogus = 1", "test", &mut cfg).unwrap_err();
        assert!(err.to_string().contains("unknown key 'bogus'"));
        let err = parse_config("port = zap", "test", &mut cfg).unwrap_err();
        assert!(err.to_string().contains("bad port"));
        let err = parse_config("just words", "test", &mut cfg).unwrap_err();
        assert!(err.to_string().contains("expected `key = value`"));
        let err = parse_config("password = \"unclosed", "test", &mut cfg).unwrap_err();
        assert!(err.to_string().contains("unclosed quote"));
        let err = parse_config("host = \"\"", "test", &mut cfg).unwrap_err();
        assert!(err.to_string().contains("host cannot be empty"));
    }

    #[test]
    fn config_escaped_quotes_and_empty_ups() {
        let mut cfg = base();
        let text = "ups = \"\"\npassword = \"a\\\"b\\\\c\" # comment\n";
        parse_config(text, "test", &mut cfg).unwrap();
        assert_eq!(cfg.ups, None);
        assert_eq!(cfg.pass.as_deref(), Some(r#"a"b\c"#));
    }

    #[test]
    fn spec_variants() {
        let mut cfg = base();
        apply_spec(&mut cfg, "myups").unwrap();
        assert_eq!(cfg.ups.as_deref(), Some("myups"));
        assert_eq!((cfg.host.as_str(), cfg.port), ("localhost", 3493));

        let mut cfg = base();
        apply_spec(&mut cfg, "myups@server").unwrap();
        assert_eq!(cfg.ups.as_deref(), Some("myups"));
        assert_eq!((cfg.host.as_str(), cfg.port), ("server", 3493));

        let mut cfg = base();
        apply_spec(&mut cfg, "myups@server:1234").unwrap();
        assert_eq!((cfg.host.as_str(), cfg.port), ("server", 1234));

        // Host-only: keep the UPS unset so the first server UPS is used.
        let mut cfg = base();
        apply_spec(&mut cfg, "@server").unwrap();
        assert_eq!(cfg.ups, None);
        assert_eq!(cfg.host, "server");

        // IPv6 bracketed (with and without port) and bare.
        let mut cfg = base();
        apply_spec(&mut cfg, "myups@[::1]:3494").unwrap();
        assert_eq!((cfg.host.as_str(), cfg.port), ("::1", 3494));

        let mut cfg = base();
        apply_spec(&mut cfg, "myups@[::1]").unwrap();
        assert_eq!((cfg.host.as_str(), cfg.port), ("::1", 3493));

        let mut cfg = base();
        apply_spec(&mut cfg, "myups@::1").unwrap();
        assert_eq!((cfg.host.as_str(), cfg.port), ("::1", 3493));

        let mut cfg = base();
        assert!(apply_spec(&mut cfg, "u@h:notaport").is_err());
        assert!(apply_spec(&mut cfg, "u@[::1").is_err());
    }
}
