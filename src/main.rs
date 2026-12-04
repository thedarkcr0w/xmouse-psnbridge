//! xmouse-psnbridge: a PlayStation Remote Play plugin for XMouse.
//!
//! XMouse starts this program with `--xmouse-plugin` and talks to it over stdin/stdout (see
//! `proto.rs`). The Remote Play protocol itself is not implemented here: it comes from
//! chiaki-rust's `chiaki-core`, a Rust port of chiaki-ng's library. This program is the glue
//! between that library and XMouse's plugin protocol.
//!
//! Run by hand it has a few helper commands (`--set-account`, `--show-account`,
//! `--self-test`).

mod account;
mod bridge;
mod consoles;
mod diag;
mod h264;
mod mapping;
mod netif;
mod out;
mod proto;
mod selftest;
mod session;
mod store;

use std::path::PathBuf;
use std::process::ExitCode;

use store::Store;

const USAGE: &str = "\
xmouse-psnbridge: PlayStation Remote Play plugin for XMouse

XMouse starts this program by itself. By hand it understands:

  --set-account <id>   remember the PSN account ID used for pairing
                       (the account number, or base64 like AbCdEfGhIjk=)
  --show-account       print the stored PSN account ID
  --set-host <ip>      the console's IP address, for when the search doesn't find it
                       (\"none\" to forget it)
  --find               search for consoles now and print what answers
  --self-test          check this build (no network, no console needed)
  --data-dir <folder>  use this folder for settings instead of the default
                       (the \"data\" folder next to this program, which is where
                       XMouse tells the plugin to keep its files)
  --version            print the version
";

/// Where settings live when XMouse isn't there to say: XMouse passes `<plugin folder>\data`,
/// and the program sits in the plugin folder, so by hand the same folder is used.
fn default_data_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("data")))
        .unwrap_or_else(|| PathBuf::from("data"))
}

/// The value after `flag`, if the flag is there.
fn value_of<'a>(args: &'a [String], flag: &str) -> Option<Option<&'a str>> {
    let at = args.iter().position(|a| a == flag)?;
    Some(args.get(at + 1).map(String::as_str))
}

/// chiaki-core reports through `tracing`. Print that to stderr, which XMouse copies into its
/// log. `XMOUSE_PSNBRIDGE_LOG` (error, warn, info, debug, trace) changes how much.
fn init_logging() {
    let level = match std::env::var("XMOUSE_PSNBRIDGE_LOG").unwrap_or_default().to_ascii_lowercase().as_str() {
        "error" => tracing::Level::ERROR,
        "warn" => tracing::Level::WARN,
        "debug" => tracing::Level::DEBUG,
        "trace" => tracing::Level::TRACE,
        _ => tracing::Level::INFO,
    };
    // stdout belongs to the protocol: every log line must go to stderr.
    let _ = tracing_subscriber::fmt()
        .with_writer(|| diag::LogWriter)
        .with_ansi(false)
        .without_time()
        .with_max_level(level)
        .try_init();
}

fn set_account(data_dir: &std::path::Path, text: Option<&str>) -> ExitCode {
    let Some(text) = text else {
        eprintln!("--set-account needs the account ID after it.");
        return ExitCode::from(2);
    };
    let id = match account::parse_account_id(text) {
        Ok(id) => id,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let (mut store, problem) = Store::load(data_dir);
    if let Some(p) = problem {
        eprintln!("warning: {p}");
    }
    store.set_account(&id);
    match store.save(data_dir) {
        Ok(()) => {
            println!("PSN account ID saved in {}", Store::path(data_dir).display());
            println!("(as base64: {})", account::to_base64(&id));
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn set_host(data_dir: &std::path::Path, text: Option<&str>) -> ExitCode {
    let Some(text) = text else {
        eprintln!("--set-host needs the console's IP address after it (or \"none\").");
        return ExitCode::from(2);
    };
    let (mut store, problem) = Store::load(data_dir);
    if let Some(p) = problem {
        eprintln!("warning: {p}");
    }
    let text = if text.eq_ignore_ascii_case("none") { "" } else { text };
    if let Err(e) = consoles::set_manual_host(&mut store, text) {
        eprintln!("{e}");
        return ExitCode::from(2);
    }
    match store.save(data_dir) {
        Ok(()) => {
            match store.manual_host() {
                Some(ip) => println!("The console will be asked directly at {ip}."),
                None => println!("No console address is set any more."),
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// `--find`: the search XMouse triggers, run by hand, saying where it asked. For working out
/// why no console shows up.
fn find(data_dir: &std::path::Path) -> ExitCode {
    let (store, _) = Store::load(data_dir);
    let asks = consoles::asks(&netif::local_networks(), &consoles::known_hosts(&store));
    println!("Asking: {}", consoles::asked_addresses(&asks).join(", "));
    match consoles::search_at(std::time::Duration::from_secs(3), &asks, &|_| false) {
        Ok(found) if found.is_empty() => {
            println!("{}", consoles::NOTHING_ANSWERED);
            ExitCode::FAILURE
        }
        Ok(found) => {
            for f in found {
                println!("{} \"{}\" at {} ({:?}), ID {}", f.model, f.name, f.addr, f.state, f.id);
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let data_dir = match value_of(&args, "--data-dir") {
        Some(Some(dir)) => PathBuf::from(dir),
        Some(None) => {
            eprintln!("--data-dir needs a folder after it.");
            return ExitCode::from(2);
        }
        None => default_data_dir(),
    };

    if has("--version") {
        println!("xmouse-psnbridge {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if has("--self-test") {
        return if selftest::run() { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    if let Some(text) = value_of(&args, "--set-account") {
        return set_account(&data_dir, text);
    }
    if has("--show-account") {
        return match Store::load(&data_dir).0.account() {
            Some(id) => {
                println!("{}", account::to_base64(&id));
                ExitCode::SUCCESS
            }
            None => {
                eprintln!("No PSN account ID is stored in {}.", Store::path(&data_dir).display());
                ExitCode::FAILURE
            }
        };
    }
    if let Some(text) = value_of(&args, "--set-host") {
        return set_host(&data_dir, text);
    }
    if has("--find") {
        return find(&data_dir);
    }
    if !has("--xmouse-plugin") {
        print!("{USAGE}");
        return ExitCode::from(2);
    }

    init_logging();
    let (out, writer) = out::spawn(std::io::stdout());
    bridge::serve(std::io::stdin().lock(), &out);
    // Let the last messages (the final status) reach XMouse before the program ends.
    out.close();
    let _ = writer.join();
    ExitCode::SUCCESS
}
