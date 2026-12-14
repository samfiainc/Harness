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
