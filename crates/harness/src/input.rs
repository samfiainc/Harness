//! A single owner for standard input.
//!
//! Both the chat prompt and approval prompts read lines from the terminal. A
//! dedicated thread performs the blocking reads on request, so the two can
//! never race for the same line and the async runtime is never blocked (or
//! kept alive at exit) by a pending read.

use std::{
    io::{BufRead, IsTerminal, Write},
    sync::mpsc,
};

use tokio::sync::oneshot;

struct Request {
    prompt: String,
    reply: oneshot::Sender<Option<String>>,
}

/// Handle to the stdin reader thread.
pub struct Input {
    requests: mpsc::Sender<Request>,
    interactive: bool,
}

impl Input {
    /// Start the reader thread. It exits when the last handle is dropped or
    /// standard input reaches end of file.
    #[must_use]
    pub fn spawn() -> Self {
        let (requests, queue) = mpsc::channel::<Request>();
        let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        // Detached on purpose: a thread blocked in `read_line` cannot be
        // joined, and must not delay process exit.
        let _ = std::thread::Builder::new().name("harness-stdin".into()).spawn(move || {
            let stdin = std::io::stdin();
            for request in queue {
                if !request.prompt.is_empty() {
                    let mut stderr = std::io::stderr().lock();
                    let _ = stderr.write_all(request.prompt.as_bytes());
                    let _ = stderr.flush();
                }
                let mut line = String::new();
                let answer = match stdin.lock().read_line(&mut line) {
                    Ok(0) | Err(_) => None,
                    Ok(_) => Some(line),
                };
                let finished = answer.is_none();
                let _ = request.reply.send(answer);
                if finished {
                    break;
                }
            }
        });
        Self { requests, interactive }
    }

    /// Whether a person is at the keyboard (stdin and stderr are terminals).
    #[must_use]
    pub const fn is_interactive(&self) -> bool {
        self.interactive
    }

    /// Print `prompt` to stderr and wait for one line. `None` means end of
    /// input: nobody is there to answer.
    pub async fn read_line(&self, prompt: impl Into<String>) -> Option<String> {
        let (reply, answer) = oneshot::channel();
        self.requests.send(Request { prompt: prompt.into(), reply }).ok()?;
        answer.await.ok().flatten()
    }
}
