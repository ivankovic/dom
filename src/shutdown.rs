/*  This file is part of the Dom smarthome app.
 *
 *  Copyright © 2026 Marko Ivankovic
 *
 *  This is anti-capitalist software, released for free use by individuals and
 *  organizations that do not operate by capitalist principles. Use is permitted
 *  by individuals working for themselves, non-profits, educational institutions,
 *  and organizations whose owners are all workers with equal equity and vote —
 *  and is not permitted to law enforcement or the military.
 *
 *  Licensed under the Anti-Capitalist Software License v1.4. See the LICENSE
 *  file for the full terms and conditions, which you must satisfy to have any
 *  licence at all.
 *
 *  Source Code: https://github.com/ivankovic/dom
 *
 *  THE SOFTWARE IS PROVIDED "AS IS", WITHOUT EXPRESS OR IMPLIED WARRANTY OF ANY
 *  KIND. IN NO EVENT SHALL THE AUTHORS BE LIABLE FOR ANY CLAIM, DAMAGES OR
 *  OTHER LIABILITY ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR
 *  THE USE OR OTHER DEALINGS IN THE SOFTWARE.
 */

//! Why Dom stopped, and noticing when it is asked to.
//!
//! Every way the process can end on purpose comes through here, so that every
//! one of them leaves a line in `dom.log`. Before this existed only headless
//! mode listened for `SIGTERM`. The interface — which is what a systemd install
//! runs, because `dtach` gives it a terminal — listened for nothing but `SIGINT`,
//! so `systemctl stop`, a reboot or a closed terminal killed it outright: no log
//! line, no terminal restore, no clean close of the database. A run that ended
//! that way was indistinguishable in the log from one that was still going, and
//! on 2026-10-21 one did exactly that and went unnoticed for six days.
//!
//! The other way to stop, a panic, is covered by `logging`'s panic hook rather
//! than here: release builds abort on panic, so there is nothing to return.

use std::fmt;

use tokio::signal::unix::{Signal, SignalKind, signal};

/// Why the process is stopping. Logged once, by `main`, on the way out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// 'q' or Ctrl-C in the interface.
    Quit,
    /// The interface's input stream ended or failed — the terminal went away
    /// without a signal saying so.
    InputClosed(String),
    /// `SIGINT` from outside: Ctrl-C to a headless run, or `kill -INT`.
    Interrupt,
    /// `SIGTERM`: what a service manager sends to stop a service.
    Terminate,
    /// `SIGHUP`: the controlling terminal closed.
    Hangup,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reason::Quit => f.write_str("quit from the interface"),
            Reason::InputClosed(why) => write!(f, "terminal input closed ({why})"),
            Reason::Interrupt => f.write_str("SIGINT"),
            Reason::Terminate => f.write_str("SIGTERM"),
            Reason::Hangup => f.write_str("SIGHUP"),
        }
    }
}

/// The three signals that ask Dom to stop, registered once.
///
/// Created once and held for the life of the loop that waits on it, rather than
/// a fresh `tokio::signal::ctrl_c()` per iteration: a signal that lands between
/// two iterations is then still queued, not lost. Registering also replaces the
/// signal's default action for the rest of the process, so whoever creates this
/// must go on to exit when it fires — which both callers do.
pub struct Signals {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
}

impl Signals {
    pub fn new() -> std::io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    /// Waits for the next of the three, and says which.
    pub async fn recv(&mut self) -> Reason {
        tokio::select! {
            _ = self.interrupt.recv() => Reason::Interrupt,
            _ = self.terminate.recv() => Reason::Terminate,
            _ = self.hangup.recv() => Reason::Hangup,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_sigterm_to_this_process_is_reported_as_terminate() {
        let mut signals = Signals::new().unwrap();
        // The handler registered above is what receives this, so it cannot kill
        // the test process. `kill` rather than a `libc` dependency for one call.
        let sent = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
        assert_eq!(signals.recv().await, Reason::Terminate);
    }

    #[test]
    fn every_reason_reads_as_a_cause() {
        assert_eq!(Reason::Terminate.to_string(), "SIGTERM");
        assert_eq!(
            Reason::InputClosed("EOF".into()).to_string(),
            "terminal input closed (EOF)"
        );
    }
}
