//! Why a pairing failed, in words the user can act on.
//!
//! The protocol library reports a failed pairing as just "failed". What the console actually
//! answered (wrong PIN, wrong account, no answer at all) only appears in the library's log.
//! That log passes through this program on its way to stderr, so the last lines are kept
//! here and read back when a pairing fails. If the log is switched off or worded differently
//! one day, the explanation falls back to the general one; nothing else depends on it.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Mutex, PoisonError};

/// Lines kept. A pairing attempt logs about a dozen.
const KEEP: usize = 64;
/// Longest line kept (a line is a sentence; anything longer is not worth holding on to).
const MAX_LINE: usize = 400;

static RECENT: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

fn remember(text: &str) {
    let mut recent = RECENT.lock().unwrap_or_else(PoisonError::into_inner);
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if recent.len() >= KEEP {
            recent.pop_front();
        }
        recent.push_back(line.chars().take(MAX_LINE).collect());
    }
}

/// Forget what was logged so far (call before the step whose failure is to be explained).
pub fn clear() {
    RECENT.lock().unwrap_or_else(PoisonError::into_inner).clear();
}

/// The log lines since the last [`clear`].
pub fn recent() -> Vec<String> {
    RECENT.lock().unwrap_or_else(PoisonError::into_inner).iter().cloned().collect()
}

/// Where the log goes: stderr (which XMouse copies into its own log), and the memory above.
pub struct LogWriter;

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        remember(&String::from_utf8_lossy(buf));
        // A closed stderr must not stop the program from working.
        let _ = std::io::stderr().write_all(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = std::io::stderr().flush();
        Ok(())
    }
}

pub const WRONG_PIN: &str = "The console did not accept the PIN. Open Settings > System > Remote Play > \
     Link Device on the console again and enter the 8 digits it shows now (a PIN is only valid \
     for a few minutes and for one try).";
pub const WRONG_ACCOUNT: &str = "The console did not accept the PSN account ID. It must be the ID of \
     the account that is signed in on the console right now. In XMouse: More > PSN account ID.";
pub const NO_ANSWER: &str = "The console did not answer the pairing request. Keep the Link Device \
     screen with the PIN open on the console while pairing, and check that a firewall on this PC \
     is not blocking xmouse-psnbridge.";
pub const IN_USE: &str = "Remote Play is already in use on this console. End the other Remote Play \
     session first.";
pub const REFUSED: &str = "The console refused the pairing. Check that the PIN is the one on the \
     console's Link Device screen right now, and that the PSN account ID belongs to the account \
     signed in on the console.";

/// Turn the library's log of a failed pairing into the sentence for the user.
pub fn explain_pairing_failure(log: &[String]) -> String {
    let has = |needle: &str| log.iter().any(|l| l.to_ascii_lowercase().contains(needle));
    // The console's own reason, when it gave one, is the best information there is.
    if has("0x80108b09") {
        return WRONG_PIN.into();
    }
    if has("0x80108b02") {
        return WRONG_ACCOUNT.into();
    }
    if has("0x80108b10") {
        return IN_USE.into();
    }
    if has("0x80108b11") {
        return "The console's system software did not accept this version of Remote Play. Update \
                the console and PSNBridge, and try again."
            .into();
    }
    if has("0x80108b15") {
        return "Remote Play on the console stopped working. Restart the console and try again.".into();
    }
    // It answered, but with an error this program has no name for: say what is known.
    if let Some(code) = log.iter().find_map(|l| l.split("Regist received HTTP code ").nth(1)) {
        let code: String = code.chars().take_while(char::is_ascii_digit).collect();
        return format!("{REFUSED} (The console answered with error {code}.)");
    }
    // Nothing came back at all.
    if has("regist search failed") || has("waiting for search response") || has("failed to connect") || has("connect failed") {
        return NO_ANSWER.into();
    }
    if has("failed to receive response") || has("timed out receiving response") {
        return "The console stopped answering in the middle of pairing. Try again with a fresh PIN.".into();
    }
    REFUSED.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|l| l.to_string()).collect()
    }

    #[test]
    fn the_consoles_own_reason_decides() {
        let wrong_pin = log(&[
            " INFO Regist connected to 192.168.1.50, sending request",
            "ERROR Regist received HTTP code 403",
            "ERROR Reported Application Reason: 0x80108b09 (Regist failed, probably invalid PIN)",
            "ERROR Regist eventually failed: unknown",
        ]);
        assert_eq!(explain_pairing_failure(&wrong_pin), WRONG_PIN);
        let wrong_account = log(&[
            "ERROR Regist received HTTP code 403",
            "ERROR Reported Application Reason: 0x80108B02 (Invalid PSN ID)",
        ]);
        assert_eq!(explain_pairing_failure(&wrong_account), WRONG_ACCOUNT);
        let in_use = log(&["ERROR Reported Application Reason: 0x80108b10 (Remote is already in use)"]);
        assert_eq!(explain_pairing_failure(&in_use), IN_USE);
    }

    #[test]
    fn silence_is_told_apart_from_a_refusal() {
        let silent = log(&[
            " INFO Regist starting search",
            " INFO Regist sending search packet",
            "ERROR Regist timed out waiting for search response",
            "ERROR Regist search failed",
        ]);
        assert_eq!(explain_pairing_failure(&silent), NO_ANSWER);
        let closed = log(&["ERROR Regist connect failed: connection refused", "ERROR Regist eventually failed to connect for request"]);
        assert_eq!(explain_pairing_failure(&closed), NO_ANSWER);
        // An error without a reason the program knows still mentions what the console said.
        let odd = log(&["ERROR Regist received HTTP code 500"]);
        let text = explain_pairing_failure(&odd);
        assert!(text.starts_with(REFUSED) && text.contains("error 500"), "{text}");
        // No log at all (logging switched off): the general explanation.
        assert_eq!(explain_pairing_failure(&[]), REFUSED);
        assert_eq!(explain_pairing_failure(&log(&["something else entirely"])), REFUSED);
    }

    #[test]
    fn the_log_memory_is_bounded() {
        // Other tests may log too; only what this test can rely on is checked.
        for i in 0..(KEEP * 3) {
            remember(&format!("diag-test line {i} {}\n\n", "x".repeat(1000)));
        }
        let lines = recent();
        assert!(lines.len() <= KEEP);
        assert!(lines.iter().all(|l| l.chars().count() <= MAX_LINE));
    }
}
