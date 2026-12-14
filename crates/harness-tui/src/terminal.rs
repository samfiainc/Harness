//! Terminal setup and teardown that survives errors, panics, and suspension.

use std::{
    io::{self, Write},
    sync::Once,
};

use anyhow::{Context, Result};
use crossterm::{
    cursor::Show,
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
        supports_keyboard_enhancement,
    },
};

/// Puts the terminal into application mode for as long as it lives. Dropping it — on a
/// normal return, an error, or an unwinding panic — restores the terminal.
pub(crate) struct TerminalGuard {
    mouse: bool,
    keyboard_enhancement: bool,
}

impl TerminalGuard {
    pub(crate) fn enter(mouse: bool) -> Result<Self> {
        install_panic_hook();
        enable_raw_mode().context("enable terminal raw mode")?;
        // Lets Shift+Enter and friends be told apart where the terminal supports it.
        let keyboard_enhancement = supports_keyboard_enhancement().unwrap_or(false);
        let guard = Self { mouse, keyboard_enhancement };
        if let Err(error) = guard.apply() {
            restore();
            return Err(error).context("enter terminal application mode");
        }
        Ok(guard)
    }

    fn apply(&self) -> io::Result<()> {
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
        if self.mouse {
            execute!(stdout, EnableMouseCapture)?;
        }
        if self.keyboard_enhancement {
            execute!(
                stdout,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
        }
        Ok(())
    }

    /// Leaves application mode temporarily (for suspension).
    pub(crate) fn pause(&self) {
        restore();
    }

    /// Re-enters application mode after [`TerminalGuard::pause`].
    pub(crate) fn resume(&self) -> Result<()> {
        enable_raw_mode().context("re-enable terminal raw mode")?;
        self.apply().context("re-enter terminal application mode")
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore();
    }
}

/// Returns the terminal to its normal state. Idempotent and best-effort: every step is
/// attempted even if an earlier one fails, because this also runs from the panic hook.
/// Clears the screen and makes the next frame repaint every cell.
///
/// This deliberately avoids [`ratatui::Terminal::clear`]: since Ratatui 0.30 it first
/// asks the terminal where the cursor is and waits for the answer. That is a round
/// trip through the same input stream the event loop reads, it blocks for up to two
/// seconds when the terminal is slow to answer, and it fails outright when nothing
/// answers at all (output going to a pipe, a recorder, some multiplexers). Resizing
/// the viewport to its current size clears and invalidates it without asking anything.
pub(crate) fn repaint<B: ratatui::backend::Backend>(
    terminal: &mut ratatui::Terminal<B>,
) -> std::result::Result<(), B::Error> {
    let size = terminal.size()?;
    terminal.resize(ratatui::layout::Rect::new(0, 0, size.width, size.height))
}

pub(crate) fn restore() {
    use std::io::IsTerminal;

    let mut stdout = io::stdout();
    if !stdout.is_terminal() {
        // Nothing was (or could have been) changed on a pipe; do not write escapes to it.
        let _ = disable_raw_mode();
        return;
    }
    // Popping flags that were never pushed is harmless: terminals ignore an empty pop.
    let _ = execute!(stdout, PopKeyboardEnhancementFlags);
    let _ =
        execute!(stdout, DisableMouseCapture, DisableBracketedPaste, LeaveAlternateScreen, Show);
    let _ = disable_raw_mode();
    let _ = stdout.flush();
}

/// Makes panics restore the terminal before the default report is printed, so the message
/// is readable and the shell is usable afterwards. Installed once per process.
pub(crate) fn install_panic_hook() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            previous(info);
        }));
    });
}

/// Stops the process like a shell job (Ctrl+Z) and waits until it is continued.
/// Returns `false` where job control is unavailable.
#[cfg(unix)]
pub(crate) async fn suspend_process() -> bool {
    use tokio::signal::unix::{SignalKind, signal};

    // Listen for the continue signal *before* stopping so it cannot be missed.
    let Ok(mut continued) = signal(SignalKind::from_raw(sigcont())) else {
        return false;
    };
    // The standard library cannot raise signals without unsafe code, so ask `kill`.
    let status = tokio::process::Command::new("kill")
        .arg("-TSTP")
        .arg(std::process::id().to_string())
        .status()
        .await;
    if !status.is_ok_and(|status| status.success()) {
        return false;
    }
    // While stopped nothing here runs; on SIGCONT both the signal and this (monotonic)
    // timeout are ready. The timeout also covers a stop that never took effect.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), continued.recv()).await;
    true
}

/// `SIGCONT`'s number, which differs between Linux (18) and the BSD family (19).
#[cfg(unix)]
const fn sigcont() -> i32 {
    if cfg!(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    )) {
        19
    } else {
        18
    }
}

#[cfg(not(unix))]
pub(crate) async fn suspend_process() -> bool {
    false
}

/// Resolves when the process is asked to terminate (SIGTERM or SIGHUP), so the terminal
/// can be restored on the way out. Never resolves where such signals do not exist.
#[cfg(unix)]
pub(crate) async fn termination_signal() {
    use tokio::signal::unix::{SignalKind, signal};

    let (Ok(mut terminate), Ok(mut hangup)) =
        (signal(SignalKind::terminate()), signal(SignalKind::hangup()))
    else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = terminate.recv() => {}
        _ = hangup.recv() => {}
    }
}

#[cfg(not(unix))]
pub(crate) async fn termination_signal() {
    std::future::pending().await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A terminal that never answers a cursor position query, like a pipe or a
    /// recorder. Counts what it was asked to do.
    struct MuteTerminal {
        inner: ratatui::backend::TestBackend,
        clears: usize,
    }

    #[derive(Debug)]
    struct NoAnswer;

    impl std::fmt::Display for NoAnswer {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("the cursor position could not be read")
        }
    }

    impl std::error::Error for NoAnswer {}

    impl ratatui::backend::Backend for MuteTerminal {
        type Error = NoAnswer;

        fn draw<'a, I>(&mut self, content: I) -> std::result::Result<(), NoAnswer>
        where
            I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
        {
            self.inner.draw(content).map_err(|_| NoAnswer)
        }

        fn hide_cursor(&mut self) -> std::result::Result<(), NoAnswer> {
            self.inner.hide_cursor().map_err(|_| NoAnswer)
        }

        fn show_cursor(&mut self) -> std::result::Result<(), NoAnswer> {
            self.inner.show_cursor().map_err(|_| NoAnswer)
        }

        fn get_cursor_position(
            &mut self,
        ) -> std::result::Result<ratatui::layout::Position, NoAnswer> {
            Err(NoAnswer)
        }

        fn set_cursor_position<P: Into<ratatui::layout::Position>>(
            &mut self,
            position: P,
        ) -> std::result::Result<(), NoAnswer> {
            self.inner.set_cursor_position(position).map_err(|_| NoAnswer)
        }

        fn clear(&mut self) -> std::result::Result<(), NoAnswer> {
            self.clears += 1;
            self.inner.clear().map_err(|_| NoAnswer)
        }

        fn clear_region(
            &mut self,
            clear_type: ratatui::backend::ClearType,
        ) -> std::result::Result<(), NoAnswer> {
            self.clears += 1;
            self.inner.clear_region(clear_type).map_err(|_| NoAnswer)
        }

        fn size(&self) -> std::result::Result<ratatui::layout::Size, NoAnswer> {
            self.inner.size().map_err(|_| NoAnswer)
        }

        fn window_size(&mut self) -> std::result::Result<ratatui::backend::WindowSize, NoAnswer> {
            self.inner.window_size().map_err(|_| NoAnswer)
        }

        fn flush(&mut self) -> std::result::Result<(), NoAnswer> {
            self.inner.flush().map_err(|_| NoAnswer)
        }
    }

    #[test]
    fn repainting_clears_and_redraws_without_asking_the_terminal_anything() {
        use ratatui::{Terminal, backend::TestBackend, widgets::Paragraph};
        let backend = MuteTerminal { inner: TestBackend::new(12, 2), clears: 0 };
        let mut terminal = Terminal::new(backend).unwrap();
        let draw = |terminal: &mut Terminal<MuteTerminal>| {
            terminal
                .draw(|frame| frame.render_widget(Paragraph::new("hello"), frame.area()))
                .unwrap();
        };
        let first_cell = |terminal: &Terminal<MuteTerminal>| {
            terminal.backend().inner.buffer()[(0, 0)].symbol().to_owned()
        };
        draw(&mut terminal);
        assert_eq!(first_cell(&terminal), "h");

        // Ratatui's own clear needs the cursor position, which this terminal never
        // gives: that is the failure repaint exists to avoid.
        assert!(terminal.clear().is_err());

        repaint(&mut terminal).unwrap();
        assert_eq!(terminal.backend().clears, 1, "the screen was cleared exactly once");
        assert_eq!(first_cell(&terminal), " ", "nothing is left on screen");
        // The next frame repaints cells that did not change since the last one.
        draw(&mut terminal);
        assert_eq!(first_cell(&terminal), "h");

        // It works at any size, including none.
        terminal.backend_mut().inner.resize(0, 0);
        repaint(&mut terminal).unwrap();
        draw(&mut terminal);
    }

    #[test]
    fn restoring_without_entering_is_harmless_and_repeatable() {
        // Not a TTY under the test harness: every step must fail soft.
        restore();
        restore();
    }

    #[test]
    fn the_panic_hook_installs_once_and_keeps_reporting_panics() {
        install_panic_hook();
        install_panic_hook();
        let result = std::panic::catch_unwind(|| panic!("expected test panic"));
        assert!(result.is_err(), "panics still propagate after the hook restores the terminal");
    }
}
