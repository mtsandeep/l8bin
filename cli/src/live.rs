//! Progress of services that build and upload at the same time.
//!
//! On a terminal each service gets one status line, updated in place, and the full output is
//! kept back and printed only if that service fails. Otherwise (`--verbose`, CI, redirected
//! output) every line prints as it happens.

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use colored::Colorize;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

/// Longest service name on a live line; a longer one would leave no room for the status.
const MAX_LIVE_NAME: usize = 24;

tokio::task_local! {
    /// The service the current build or upload belongs to.
    static CURRENT: Arc<Row>;
}

/// The board on screen, for Ctrl+C.
static ACTIVE: Mutex<Option<Arc<Board>>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Print one line of a build or upload, or keep it back if its service has a live line.
pub fn say(line: impl Into<String>) {
    let line = line.into();
    if !keep_back(&line) {
        crate::build::print_above_spinner(|| println!("{line}"));
    }
}

/// Like [`say`], on stderr.
pub fn say_err(line: impl Into<String>) {
    let line = line.into();
    if !keep_back(&line) {
        crate::build::print_above_spinner(|| eprintln!("{line}"));
    }
}

fn keep_back(line: &str) -> bool {
    CURRENT
        .try_with(|row| {
            let live = row.bar.is_some();
            if live {
                lock(&row.state).steps.push(line.to_string());
            }
            live
        })
        .unwrap_or(false)
}

/// One step of the full output, led by the service name if the work belongs to one.
pub fn step(icon: impl std::fmt::Display, text: impl std::fmt::Display) {
    match CURRENT.try_with(Arc::clone) {
        Ok(row) => row.step(icon, text),
        Err(_) => say(format!("  {icon} {text}")),
    }
}

/// Update the live line of the current service. Does nothing without one.
pub fn status(text: impl Into<String>) {
    let _ = CURRENT.try_with(|row| row.status(text));
}

/// Whether the current service has a live line, so nothing else may write to the terminal.
pub fn is_live() -> bool {
    CURRENT.try_with(|row| row.bar.is_some()).unwrap_or(false)
}

/// Run a command that writes to the terminal, or capture its output under a live line.
pub fn run_command(cmd: &mut std::process::Command) -> std::io::Result<std::process::ExitStatus> {
    if !is_live() {
        return cmd.status();
    }
    let output = cmd.output()?;
    if !output.status.success() {
        say_err(String::from_utf8_lossy(&output.stdout).trim_end());
        say_err(String::from_utf8_lossy(&output.stderr).trim_end());
    }
    Ok(output.status)
}

/// One service, or several that share an image.
pub struct Row {
    /// Name, padded and coloured, to start each line.
    label: String,
    /// The live line. `None` prints every step instead.
    bar: Option<ProgressBar>,
    state: Mutex<RowState>,
}

#[derive(Default)]
struct RowState {
    /// What the row is doing. Empty until it starts.
    status: String,
    steps: Vec<String>,
    /// Closing line of a finished row.
    summary: Option<String>,
    failed: bool,
}

impl Row {
    /// Attribute everything `work` prints to this service.
    pub fn track<F: Future>(self: &Arc<Self>, work: F) -> impl Future<Output = F::Output> + use<F> {
        CURRENT.scope(self.clone(), work)
    }

    /// [`Row::track`] for blocking work.
    pub fn track_blocking<T>(self: &Arc<Self>, work: impl FnOnce() -> T) -> T {
        CURRENT.sync_scope(self.clone(), work)
    }

    /// One line of the full output.
    pub fn step(&self, icon: impl std::fmt::Display, text: impl std::fmt::Display) {
        let line = format!("    {}  {icon} {text}", self.label);
        match self.bar {
            Some(_) => lock(&self.state).steps.push(line),
            None => crate::build::print_above_spinner(|| println!("{line}")),
        }
    }

    pub fn status(&self, text: impl Into<String>) {
        let Some(bar) = &self.bar else { return };
        let text = text.into();
        let started = std::mem::replace(&mut lock(&self.state).status, text.clone());
        if started.is_empty() {
            bar.set_style(line_style("{spinner:.cyan} {wide_msg}"));
            bar.enable_steady_tick(Duration::from_millis(100));
        }
        bar.set_message(text);
    }

    /// End the live line with a summary.
    pub fn done(&self, summary: String) {
        self.end(format!("{} {summary}", "✓".green()), false);
    }

    /// End the live line and print this service's full output when the board closes.
    pub fn fail(&self) {
        self.end(format!("{} Failed", "✗".red()), true);
    }

    fn end(&self, line: String, failed: bool) {
        let Some(bar) = &self.bar else { return };
        {
            let mut state = lock(&self.state);
            state.summary = Some(line.clone());
            state.failed = failed;
        }
        bar.disable_steady_tick();
        bar.set_style(line_style("{wide_msg}"));
        bar.set_message(line);
    }

    /// What stays on screen for this row.
    fn closing_text(&self) -> String {
        let state = lock(&self.state);
        match &state.summary {
            Some(summary) => summary.clone(),
            None if state.status.is_empty() => "– Not started".dimmed().to_string(),
            None => format!("– Stopped ({})", state.status).dimmed().to_string(),
        }
    }
}

/// `{wide_msg}` cuts the text at the terminal width, so a line never wraps.
fn line_style(rest: &str) -> ProgressStyle {
    ProgressStyle::with_template(&format!("    {{prefix}}  {rest}"))
        .unwrap_or_else(|_| ProgressStyle::default_spinner())
}

pub struct Board {
    /// `None` when every line prints as it happens.
    bars: Option<MultiProgress>,
    rows: Vec<Arc<Row>>,
}

impl Board {
    /// `live` asks for status lines; they also need a terminal.
    pub fn open(names: &[String], live: bool) -> Arc<Self> {
        let bars = Some(MultiProgress::new())
            .filter(|bars| live && !bars.is_hidden() && std::io::IsTerminal::is_terminal(&std::io::stdout()));
        let widest = |names: &[String]| names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
        let width = widest(names);
        let short: Vec<String> = names.iter().map(|n| shorten(n, MAX_LIVE_NAME)).collect();
        let short_width = widest(&short);
        let rows = names
            .iter()
            .zip(&short)
            .map(|(name, short)| {
                let bar = bars.as_ref().map(|bars| {
                    let bar = bars.add(ProgressBar::new_spinner());
                    bar.set_style(line_style("{wide_msg}"));
                    bar.set_prefix(format!("{short:<short_width$}").cyan().to_string());
                    bar.set_message("  Waiting".dimmed().to_string());
                    bar
                });
                Arc::new(Row { label: format!("{name:<width$}").cyan().to_string(), bar, state: Mutex::default() })
            })
            .collect();
        let board = Arc::new(Self { bars, rows });
        if board.is_live() {
            *lock(&ACTIVE) = Some(board.clone());
        }
        board
    }

    pub fn is_live(&self) -> bool {
        self.bars.is_some()
    }

    pub fn row(&self, index: usize) -> &Arc<Row> {
        &self.rows[index]
    }

    /// Replace the live lines with ordinary text, followed by the full output of a failed
    /// service. The caller's error then comes last.
    pub fn close(&self) {
        // Ctrl+C keeps this lock until the process ends, so it never prints alongside.
        let mut active = lock(&ACTIVE);
        self.print_closing_lines();
        for row in &self.rows {
            let state = lock(&row.state);
            if state.failed {
                println!();
                state.steps.iter().filter(|s| !s.is_empty()).for_each(|step| println!("{step}"));
            }
        }
        *active = None;
    }

    fn print_closing_lines(&self) {
        let Some(bars) = &self.bars else { return };
        self.rows.iter().filter_map(|row| row.bar.as_ref()).for_each(ProgressBar::finish_and_clear);
        let _ = bars.clear();
        for row in &self.rows {
            println!("    {}  {}", row.label, row.closing_text());
        }
    }
}

fn shorten(name: &str, max: usize) -> String {
    if name.chars().count() <= max {
        return name.to_string();
    }
    name.chars().take(max - 1).chain(['…']).collect()
}

/// End the process on Ctrl+C with the terminal as it was.
pub fn exit_cleanly_on_ctrl_c() {
    tokio::spawn(async {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel();
        }
    });
}

/// End the process as cancelled: live lines closed, and the cursor back after a menu, which
/// hides it. A second caller waits on the lock until the process is gone.
pub fn cancel() -> ! {
    let active = lock(&ACTIVE);
    match active.as_ref() {
        Some(board) => board.print_closing_lines(),
        None => eprintln!(),
    }
    let _ = dialoguer::console::Term::stderr().show_cursor();
    eprintln!("  Cancelled");
    std::process::exit(130);
}

/// Whether the error is Ctrl+C at a prompt. On Linux and macOS the prompt returns one next to
/// raising the signal, so either can arrive first.
pub fn is_cancelled(error: &anyhow::Error) -> bool {
    error.chain().filter_map(|cause| cause.downcast_ref()).any(prompt_interrupted)
}

fn prompt_interrupted(error: &dialoguer::Error) -> bool {
    let dialoguer::Error::IO(io) = error;
    io.kind() == std::io::ErrorKind::Interrupted
}

/// The answer to a prompt, or `fallback` if it can't be asked. Ctrl+C is not an answer.
pub fn answer_or<T>(answer: dialoguer::Result<T>, fallback: T) -> T {
    match answer {
        Ok(answer) => answer,
        Err(e) if prompt_interrupted(&e) => cancel(),
        Err(_) => fallback,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shorten_keeps_names_that_fit() {
        assert_eq!(shorten("backend", 8), "backend");
        assert_eq!(shorten("backend, worker", 8), "backend…");
    }

    #[test]
    fn only_an_interrupted_prompt_is_a_cancel() {
        let prompt = |kind: std::io::ErrorKind| dialoguer::Error::IO(kind.into());
        let interrupted = std::io::ErrorKind::Interrupted;

        assert!(is_cancelled(&anyhow::Error::from(prompt(interrupted)).context("picking a server")));
        assert!(!is_cancelled(&prompt(std::io::ErrorKind::NotConnected).into()));
        assert!(!is_cancelled(&std::io::Error::from(interrupted).into()));
        assert_eq!(answer_or(Err(prompt(std::io::ErrorKind::NotConnected)), 7), 7);
    }

    #[tokio::test]
    async fn live_row_keeps_its_output_back() {
        let row = Arc::new(Row { label: "web".to_string(), bar: Some(ProgressBar::hidden()), state: Mutex::default() });
        assert!(!is_live());
        row.track(async {
            assert!(is_live());
            say("from the build");
            status("Building");
        })
        .await;
        assert_eq!(lock(&row.state).steps, ["from the build"]);
        assert!(row.closing_text().contains("Stopped (Building)"));

        row.done("1 MiB".to_string());
        assert!(row.closing_text().ends_with("1 MiB"));
    }

    #[tokio::test]
    async fn printing_row_keeps_nothing_back() {
        let row = Arc::new(Row { label: "web".to_string(), bar: None, state: Mutex::default() });
        row.track(async {
            assert!(!is_live());
            say("shown right away");
        })
        .await;
        assert!(lock(&row.state).steps.is_empty());
    }
}
