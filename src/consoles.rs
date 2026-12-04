//! Finding, pairing and waking consoles: the glue between XMouse's questions and chiaki's
//! discovery and registration code.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use chiaki_core::discovery::{
    self, DiscoveryCmd, DiscoveryHost, DiscoveryHostState, DiscoveryPacket, DISCOVERY_PORT_LOCAL_MAX,
    DISCOVERY_PORT_LOCAL_MIN, DISCOVERY_PORT_PS4, DISCOVERY_PORT_PS5, DISCOVERY_PROTOCOL_VERSION_PS4,
    DISCOVERY_PROTOCOL_VERSION_PS5,
};
use chiaki_core::regist::{Regist, RegistEvent, RegistInfo};
use chiaki_core::Target;

use crate::account;
use crate::diag;
use crate::netif::{self, LocalNet};
use crate::proto::{ConsoleEntry, ConsoleState};
use crate::store::{self, Pairing, Store};

/// How long a plain "which consoles are there" search listens. Consoles answer within
/// milliseconds; the rest is margin for Wi-Fi.
const LIST_SEARCH: Duration = Duration::from_millis(2000);
/// How often the search question is repeated while listening (UDP packets do get lost).
const SEARCH_REPEAT: Duration = Duration::from_millis(500);
/// Registration is two short exchanges; chiaki gives each one three seconds.
const REGIST_TIMEOUT: Duration = Duration::from_secs(20);
/// Never keep more consoles than XMouse would take anyway.
const MAX_FOUND: usize = 32;
/// How long one wait for an answer lasts before the clock is looked at again.
const RECV_POLL: Duration = Duration::from_millis(50);
/// Never ask more addresses than this in one search (a PC has a handful of networks).
const MAX_ASKED: usize = 24;

/// What the log (and `--find`) says when a search got no answer at all.
pub const NOTHING_ANSWERED: &str = "No console answered. If the console is on (or in rest mode) and \
     on the same network: allow xmouse-psnbridge through the firewall on this PC, or enter the \
     console's IP address in XMouse (More > PlayStation IP address).";

/// A console that answered the search.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub id: String,
    pub name: String,
    /// "PS5" or "PS4", as the console calls itself.
    pub model: String,
    pub ps5: bool,
    pub state: DiscoveryHostState,
    /// Its IP address.
    pub addr: String,
    /// Which generation of the protocol its system software speaks.
    pub target: Target,
}

/// Turn chiaki's discovery answer into ours. `None` for answers without a usable ID: the ID
/// becomes a key in the settings file and goes to XMouse, so it must be plain.
pub fn found_from_host(host: &DiscoveryHost) -> Option<Found> {
    let id = host.host_id.as_deref()?.trim();
    if !store::valid_console_id(id) {
        return None;
    }
    let ps5 = host.is_ps5();
    let model = match host.host_type.as_deref().map(str::trim) {
        Some(t) if !t.is_empty() => t.chars().filter(|c| !c.is_control()).take(40).collect(),
        _ => if ps5 { "PS5" } else { "PS4" }.to_string(),
    };
    let name = match host.host_name.as_deref().map(str::trim) {
        Some(n) if !n.is_empty() => n.chars().filter(|c| !c.is_control()).take(80).collect(),
        _ => model.clone(),
    };
    Some(Found {
        id: id.to_string(),
        name,
        model,
        ps5,
        state: host.state,
        addr: host.host_addr.clone(),
        target: host.system_version_target(),
    })
}

/// One place the search question is sent to, and which console generation's question it is
/// (PS4 and PS5 listen on different ports and expect different version strings).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ask {
    pub addr: SocketAddr,
    pub version: &'static str,
}

/// Where to send the search: the "everyone" address, the broadcast address of every network
/// this PC is on (`nets`; see `netif.rs` for why the first alone is not enough), and each
/// address in `also_ask` directly (the address the user typed in, and where paired consoles
/// were last seen). Asking an address directly also works where broadcasts don't: across
/// some Wi-Fi access points, and through firewalls that only let answers to direct
/// questions back in.
pub fn asks(nets: &[LocalNet], also_ask: &[String]) -> Vec<Ask> {
    let mut ips = vec![Ipv4Addr::BROADCAST];
    let direct = also_ask.iter().filter_map(|h| h.trim().parse::<Ipv4Addr>().ok());
    // Direct addresses first after the general broadcast: if the list is ever cut, the
    // address the user gave must not be what is dropped.
    for ip in direct.chain(netif::broadcasts(nets)) {
        if !ips.contains(&ip) && !ip.is_unspecified() {
            ips.push(ip);
        }
    }
    ips.truncate(MAX_ASKED);
    ips.iter()
        .flat_map(|ip| {
            [
                (DISCOVERY_PORT_PS4, DISCOVERY_PROTOCOL_VERSION_PS4),
                (DISCOVERY_PORT_PS5, DISCOVERY_PROTOCOL_VERSION_PS5),
            ]
            .map(|(port, version)| Ask { addr: SocketAddr::new(IpAddr::V4(*ip), port), version })
        })
        .collect()
}

/// The addresses in `asks`, each once, for messages.
pub fn asked_addresses(asks: &[Ask]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for a in asks {
        let ip = a.addr.ip().to_string();
        if !out.contains(&ip) {
            out.push(ip);
        }
    }
    out
}

/// The socket a search uses. A small fixed range of local ports is tried first, so that a
/// firewall rule made for the search keeps matching; any free port otherwise.
fn search_socket() -> std::io::Result<UdpSocket> {
    let sock = match (DISCOVERY_PORT_LOCAL_MIN..=DISCOVERY_PORT_LOCAL_MAX)
        .find_map(|port| UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).ok())
    {
        Some(sock) => sock,
        None => UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?,
    };
    sock.set_broadcast(true)?;
    sock.set_read_timeout(Some(RECV_POLL))?;
    Ok(sock)
}

/// Ask the local network which consoles are there and listen for `wait`.
///
/// `also_ask` are addresses to ask directly (see [`asks`]). `enough` can end the search
/// early, e.g. as soon as the one wanted console has answered.
pub fn search(
    wait: Duration,
    also_ask: &[String],
    enough: &dyn Fn(&[Found]) -> bool,
) -> Result<Vec<Found>, String> {
    let asks = asks(&netif::local_networks(), also_ask);
    // The tests never put a question on the real network: only this PC itself is asked.
    #[cfg(test)]
    let asks: Vec<Ask> = asks.into_iter().filter(|a| a.addr.ip().is_loopback()).collect();
    search_at(wait, &asks, enough)
}

/// Send the search question to `asks` (repeating it, since UDP packets do get lost) and
/// collect the answers for `wait`.
///
/// The question's text and the reading of the answers are the protocol library's; sending
/// and receiving is done here, on one socket and one thread, because of how Windows reports
/// a question nobody was listening for: asking an address directly on a port that is closed
/// there (a PS5 has no PS4 search port, and the other way round) makes the next read on the
/// socket fail with "connection reset". That says nothing about the other answers, so it is
/// skipped; treating it as the end of the search would lose the console's real answer.
pub fn search_at(wait: Duration, asks: &[Ask], enough: &dyn Fn(&[Found]) -> bool) -> Result<Vec<Found>, String> {
    chiaki_core::error::lib_init().map_err(|e| format!("The network is not available ({e})."))?;
    let sock = search_socket().map_err(|e| format!("Could not open a socket to search for consoles ({e})."))?;

    // A console answers every repeat of the question: its latest answer is kept.
    let mut by_id: BTreeMap<String, Found> = BTreeMap::new();
    let deadline = Instant::now() + wait;
    let mut next_send = Instant::now();
    let mut sent_any = false;
    let mut buf = [0u8; 2048];
    loop {
        let now = Instant::now();
        if now >= next_send {
            next_send = now + SEARCH_REPEAT;
            for ask in asks {
                let packet = DiscoveryPacket {
                    cmd: DiscoveryCmd::Srch,
                    protocol_version: Some(ask.version.to_string()),
                    user_credential: 0,
                };
                if let Some(text) = discovery::packet_fmt(&packet) {
                    let mut bytes = text.into_bytes();
                    bytes.push(0); // the question goes out with its closing zero byte
                    sent_any |= sock.send_to(&bytes, ask.addr).is_ok();
                }
            }
        }
        if now >= deadline {
            break;
        }
        match sock.recv_from(&mut buf) {
            Ok((n, from)) => {
                let answer = discovery::srch_response_parse(from, &buf[..n]).ok();
                if let Some(found) = answer.as_ref().and_then(found_from_host) {
                    if by_id.len() < MAX_FOUND || by_id.contains_key(&found.id) {
                        by_id.insert(found.id.clone(), found);
                        let so_far: Vec<Found> = by_id.values().cloned().collect();
                        if enough(&so_far) {
                            break;
                        }
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::ConnectionReset | ErrorKind::Interrupted
                ) => {}
            // Anything else (the network went away): don't spin, keep trying until the time is up.
            Err(_) => std::thread::sleep(RECV_POLL),
        }
    }
    let found: Vec<Found> = by_id.into_values().collect();
    if found.is_empty() && !sent_any {
        return Err("Could not send the search for consoles. Is this PC connected to a network?".into());
    }
    Ok(found)
}

/// The addresses to ask directly: the one the user gave, and where paired consoles were
/// last seen.
pub fn known_hosts(store: &Store) -> Vec<String> {
    let manual = store.manual_host().map(|ip| ip.to_string());
    manual
        .into_iter()
        .chain(store.consoles.values().map(|p| p.last_host.clone()))
        .filter(|h| !h.is_empty())
        .collect()
}

/// Remember (or with an empty text, forget) the console's address as the user typed it.
/// Returns whether anything changed. Only a plain IPv4 address is taken: a name would have
/// to be looked up on every search, and consoles don't announce one.
pub fn set_manual_host(store: &mut Store, text: &str) -> Result<bool, String> {
    let text = text.trim();
    let new = if text.is_empty() {
        None
    } else {
        let ip: Ipv4Addr = text.parse().map_err(|_| {
            "The console's IP address must look like 192.168.1.50. The console shows it under \
             Settings > Network > View Connection Status."
                .to_string()
        })?;
        if ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast() {
            return Err("That is not the address of one device.".into());
        }
        Some(ip.to_string())
    };
    let changed = store.manual_host != new;
    store.manual_host = new;
    Ok(changed)
}

/// Take in what XMouse sends along with a request for the console list: the account ID it
/// asked the user for (`account_id`) and the console's address (`host`; present but empty
/// means "forget it"). Storing the account ID here, not only when pairing, means it is
/// there from the first time XMouse talks to the plugin. Returns whether the store changed,
/// and what could not be used (for the log; a console list is still worth giving).
pub fn remember_extra(store: &mut Store, extra: &BTreeMap<String, String>) -> (bool, Vec<String>) {
    let mut changed = false;
    let mut notes = Vec::new();
    if let Some(text) = extra.get("account_id").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        match account::parse_account_id(text) {
            Ok(id) => {
                changed |= store.account() != Some(id);
                store.set_account(&id);
            }
            Err(e) => notes.push(e),
        }
    }
    if let Some(text) = extra.get("host") {
        match set_manual_host(store, text) {
            Ok(c) => changed |= c,
            Err(e) => notes.push(e),
        }
    }
    (changed, notes)
}

fn console_state(state: DiscoveryHostState) -> ConsoleState {
    match state {
        DiscoveryHostState::Ready => ConsoleState::On,
        DiscoveryHostState::Standby => ConsoleState::Standby,
        DiscoveryHostState::Unknown => ConsoleState::Unknown,
    }
}

/// Put what the search found together with what is paired. Paired consoles that didn't
/// answer are still listed (state unknown: switched off, or on another network), so they
/// don't vanish from XMouse's list.
pub fn merge_list(found: &[Found], store: &Store) -> Vec<ConsoleEntry> {
    let mut list: Vec<ConsoleEntry> = found
        .iter()
        .map(|f| ConsoleEntry {
            id: f.id.clone(),
            name: f.name.clone(),
            model: f.model.clone(),
            state: console_state(f.state),
            needs_pairing: !store.consoles.contains_key(&f.id),
        })
        .collect();
    for (id, pairing) in &store.consoles {
        if found.iter().any(|f| &f.id == id) {
            continue;
        }
        let model = if pairing.ps5 { "PS5" } else { "PS4" };
        list.push(ConsoleEntry {
            id: id.clone(),
            name: if pairing.name.is_empty() { model.to_string() } else { pairing.name.clone() },
            model: model.to_string(),
            state: ConsoleState::Unknown,
            needs_pairing: false,
        });
    }
    list.truncate(MAX_FOUND);
    list
}

/// `list_consoles`: take in what XMouse sent along, search, remember where paired consoles
/// are now, and build the list. The second value is for the log: what went wrong, or why
/// the list may be empty.
pub fn list(data_dir: &Path, extra: &BTreeMap<String, String>) -> (Vec<ConsoleEntry>, Vec<String>) {
    let (mut store, _) = Store::load(data_dir);
    let (mut changed, mut notes) = remember_extra(&mut store, extra);
    let hosts = known_hosts(&store);
    let list = match search(LIST_SEARCH, &hosts, &|_| false) {
        Ok(found) => {
            changed |= remember_hosts(&mut store, &found);
            if found.is_empty() {
                let asked = asked_addresses(&asks(&netif::local_networks(), &hosts));
                notes.push(format!("{NOTHING_ANSWERED} (Asked: {}.)", asked.join(", ")));
            }
            merge_list(&found, &store)
        }
        // Still show what is paired.
        Err(e) => {
            notes.push(e);
            merge_list(&[], &store)
        }
    };
    if changed {
        if let Err(e) = store.save(data_dir) {
            notes.push(e);
        }
    }
    (list, notes)
}

/// Note the current address (and name) of paired consoles. Returns whether anything changed.
pub fn remember_hosts(store: &mut Store, found: &[Found]) -> bool {
    let mut changed = false;
    for f in found {
        if let Some(p) = store.consoles.get_mut(&f.id) {
            if p.last_host != f.addr || p.name != f.name {
                p.last_host = f.addr.clone();
                p.name = f.name.clone();
                changed = true;
            }
        }
    }
    changed
}

/// The PIN the console shows under Settings, Remote Play, Link Device: eight digits. People
/// type it the way it is displayed, in two groups, so spaces and dashes are allowed.
pub fn parse_pin(text: &str) -> Result<u32, String> {
    // Any kind of space: a PIN copied from a web page or a chat can carry non-breaking ones.
    let digits: String = text.chars().filter(|c| !(c.is_whitespace() || *c == '-')).collect();
    if digits.len() != 8 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err("The PIN is the 8 digits the console shows under Settings > Remote Play > Link Device.".into());
    }
    digits.parse().map_err(|_| "The PIN is not a number.".to_string())
}

/// Which account ID to pair with: the one in the request if there is one (it is then also
/// remembered), otherwise the stored one. A clear sentence if neither exists.
pub fn account_for_pairing(
    store: &mut Store,
    extra: &BTreeMap<String, String>,
) -> Result<(account::AccountId, bool), String> {
    match extra.get("account_id").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(text) => {
            let id = account::parse_account_id(text)?;
            let changed = store.account() != Some(id);
            store.set_account(&id);
            Ok((id, changed))
        }
        None => store.account().map(|id| (id, false)).ok_or_else(|| {
            "No PSN account ID is set. Pairing needs the ID of the PlayStation account that is \
             signed in on the console. Enter it in XMouse (More > PSN account ID), or set it with: \
             xmouse-psnbridge --set-account <id> (see the PSNBridge README for how to find it)."
                .to_string()
        }),
    }
}

/// `pair`: register this PC with the console, using the PIN on its screen.
pub fn pair(
    data_dir: &Path,
    console_id: &str,
    pin: &str,
    extra: &BTreeMap<String, String>,
) -> Result<(), String> {
    if !store::valid_console_id(console_id) {
        return Err("Unknown console.".into());
    }
    let (mut store, _) = Store::load(data_dir);
    // Checked before anything touches the network, so a missing ID is reported at once.
    let (account_id, mut changed) = account_for_pairing(&mut store, extra)?;
    if let Some(host) = extra.get("host") {
        changed |= set_manual_host(&mut store, host)?;
    }
    if changed {
        store.save(data_dir)?;
    }
    let pin = parse_pin(pin)?;

    let found = search(Duration::from_secs(4), &known_hosts(&store), &|list| {
        list.iter().any(|f| f.id == console_id)
    })?;
    let console = found.into_iter().find(|f| f.id == console_id).ok_or_else(|| {
        "The console did not answer. It must be switched on (not in rest mode) and on the same \
         network as this PC. If it is, enter its IP address in XMouse (More > PlayStation IP address)."
            .to_string()
    })?;
    if console.state == DiscoveryHostState::Standby {
        return Err("The console is in rest mode. Switch it on and open Settings > Remote Play > Link Device.".into());
    }
    let target = pairing_target(&console);

    diag::clear();
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let regist = Regist::start(
        RegistInfo {
            target,
            host: console.addr.clone(),
            broadcast: false,
            psn_online_id: None,
            psn_account_id: account_id,
            pin,
            console_pin: 0,
        },
        Arc::new(move |event| {
            let _ = tx.lock().unwrap_or_else(PoisonError::into_inner).send(event);
        }),
    )
    .map_err(|e| format!("Could not start pairing ({e})."))?;
    let event = rx.recv_timeout(REGIST_TIMEOUT);
    if matches!(event, Err(RecvTimeoutError::Timeout)) {
        regist.stop();
    }
    regist.fini(); // waits for chiaki's registration thread

    let host = match event {
        Ok(RegistEvent::FinishedSuccess(host)) => host,
        Ok(RegistEvent::FinishedCanceled) | Err(_) => {
            return Err("Pairing took too long and was stopped. Try again with a fresh PIN.".into())
        }
        // chiaki reports only "failed" here; what the console answered is in its log.
        Ok(RegistEvent::FinishedFailed) => return Err(diag::explain_pairing_failure(&diag::recent())),
    };

    let name = if host.server_nickname.trim().is_empty() { console.name.clone() } else { host.server_nickname.clone() };
    store.consoles.insert(
        console_id.to_string(),
        Pairing {
            name: name.chars().filter(|c| !c.is_control()).take(80).collect(),
            ps5: target.is_ps5(),
            target: target.value(),
            regist_key: store::to_hex(&host.rp_regist_key),
            rp_key: store::to_hex(&host.rp_key),
            mac: store::to_hex(&host.server_mac),
            last_host: console.addr,
        },
    );
    store.save(data_dir).map_err(|e| format!("Paired, but the pairing could not be saved: {e}"))
}

/// Which generation of the pairing exchange to use with this console. One whose system
/// software this code can't place is treated as the newest of its kind, which is what a
/// current console is. A PS5 always gets a PS5 exchange, whatever its version number says:
/// the PS4 exchanges use another address and other keys, and can never work with it.
pub fn pairing_target(console: &Found) -> Target {
    match console.target {
        t if !t.is_unknown() && t.is_ps5() == console.ps5 => t,
        _ if console.ps5 => Target::Ps5_1,
        _ => Target::Ps4_10,
    }
}

/// The number the console expects in a wake-up packet. The registration key is text (hex
/// digits, padded with zero bytes); the console wants that text read as one hexadecimal
/// number. This is how chiaki derives it.
pub fn wake_credential(regist_key: &[u8; store::KEY_SIZE]) -> Option<u64> {
    let end = regist_key.iter().position(|&b| b == 0).unwrap_or(regist_key.len());
    let text = std::str::from_utf8(&regist_key[..end]).ok()?;
    if text.is_empty() || text.len() > 16 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(text, 16).ok()
}

/// Send the wake-up packet to `host` (an IP address, or the broadcast address).
pub fn send_wake(pairing: &Pairing, host: &str) -> Result<(), String> {
    let key = pairing.regist_key_bytes().ok_or("The stored pairing is damaged. Pair the console again.")?;
    let credential = wake_credential(&key).ok_or("The stored pairing can't be used to wake the console. Pair it again.")?;
    discovery::wakeup(None, host, credential, pairing.ps5)
        .map_err(|e| format!("The wake-up message could not be sent ({e})."))
}

/// Where a wake-up goes when the console didn't answer the search: its last known address,
/// the address the user gave, and every network as a broadcast (each network's own broadcast
/// address too, for the same reason the search uses them).
pub fn wake_hosts(pairing: &Pairing, store: &Store, nets: &[LocalNet]) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    let mut add = |host: String| {
        if !host.is_empty() && !hosts.contains(&host) {
            hosts.push(host);
        }
    };
    add(pairing.last_host.clone());
    add(store.manual_host().map(|ip| ip.to_string()).unwrap_or_default());
    add(Ipv4Addr::BROADCAST.to_string());
    for b in netif::broadcasts(nets) {
        add(b.to_string());
    }
    hosts
}

/// `wake`: bring a paired console out of rest mode. Succeeds when the wake-up message is on
/// its way (or the console is already on); it does not wait for the console to finish
/// starting.
pub fn wake(data_dir: &Path, console_id: &str) -> Result<(), String> {
    if !store::valid_console_id(console_id) {
        return Err("Unknown console.".into());
    }
    let (mut store, _) = Store::load(data_dir);
    let Some(pairing) = store.consoles.get(console_id).cloned() else {
        return Err("This console is not paired yet, so it can't be woken from here.".into());
    };
    chiaki_core::error::lib_init().map_err(|e| format!("The network is not available ({e})."))?;

    // A console in rest mode still answers the search, which tells us its current address.
    let found = search(Duration::from_millis(1500), &known_hosts(&store), &|list| {
        list.iter().any(|f| f.id == console_id)
    })
    .unwrap_or_default();
    let console = found.iter().find(|f| f.id == console_id);
    if remember_hosts(&mut store, &found) {
        let _ = store.save(data_dir);
    }
    if let Some(c) = console {
        if c.state == DiscoveryHostState::Ready {
            return Ok(()); // already on
        }
    }
    let mut hosts: Vec<String> = Vec::new();
    if let Some(c) = console {
        hosts.push(c.addr.clone());
    }
    hosts.extend(wake_hosts(&pairing, &store, &netif::local_networks()));
    hosts.dedup();
    let mut last_error = None;
    let mut sent = false;
    for host in &hosts {
        match send_wake(&pairing, host) {
            Ok(()) => sent = true,
            Err(e) => last_error = Some(e),
        }
    }
    if sent {
        Ok(())
    } else {
        Err(last_error.unwrap_or_else(|| "The wake-up message could not be sent.".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(id: &str, code_ready: bool, ps5: bool) -> DiscoveryHost {
        DiscoveryHost {
            state: if code_ready { DiscoveryHostState::Ready } else { DiscoveryHostState::Standby },
            host_request_port: 997,
            host_addr: "192.168.1.50".into(),
            system_version: Some(if ps5 { "09000002" } else { "11000000" }.into()),
            device_discovery_protocol_version: Some(
                if ps5 { DISCOVERY_PROTOCOL_VERSION_PS5 } else { DISCOVERY_PROTOCOL_VERSION_PS4 }.into(),
            ),
            host_name: Some("Living room".into()),
            host_type: Some(if ps5 { "PS5" } else { "PS4" }.into()),
            host_id: Some(id.into()),
            running_app_titleid: None,
            running_app_name: None,
        }
    }

    fn pairing(ps5: bool) -> Pairing {
        Pairing {
            name: "Old name".into(),
            ps5,
            target: 0,
            regist_key: store::to_hex(b"4f6a2b1c\0\0\0\0\0\0\0\0"),
            rp_key: "00112233445566778899aabbccddeeff".into(),
            mac: String::new(),
            last_host: "192.168.1.7".into(),
        }
    }

    #[test]
    fn discovery_answers_become_consoles() {
        let f = found_from_host(&host("AABBCCDDEEFF", true, true)).unwrap();
        assert_eq!((f.id.as_str(), f.name.as_str(), f.model.as_str()), ("AABBCCDDEEFF", "Living room", "PS5"));
        assert!(f.ps5);
        assert_eq!(f.target, Target::Ps5_1);
        let f = found_from_host(&host("001122334455", false, false)).unwrap();
        assert!(!f.ps5);
        assert_eq!(f.state, DiscoveryHostState::Standby);
        assert_eq!(f.target, Target::Ps4_10);
    }

    #[test]
    fn answers_from_the_network_are_not_trusted() {
        // No ID, or an ID that could not safely be a settings key: skipped.
        let mut h = host("x", true, true);
        h.host_id = None;
        assert_eq!(found_from_host(&h), None);
        for bad in ["", "../../x", "a b", "id\nwith\nlines", &"A".repeat(300)] {
            assert_eq!(found_from_host(&host(bad, true, true)), None, "{bad:?}");
        }
        // Missing or odd names fall back; control characters are removed; length is bounded.
        let mut h = host("AB12", true, false);
        h.host_name = None;
        h.host_type = None;
        h.system_version = Some("not a number".into());
        let f = found_from_host(&h).unwrap();
        assert_eq!((f.name.as_str(), f.model.as_str()), ("PS4", "PS4"));
        h.host_name = Some(format!("evil\u{7}\n{}", "n".repeat(500)));
        let f = found_from_host(&h).unwrap();
        assert_eq!(f.name.chars().count(), 80);
        assert!(!f.name.chars().any(char::is_control));
    }

    #[test]
    fn the_list_joins_what_answered_with_what_is_paired() {
        let mut store = Store::default();
        store.consoles.insert("PAIREDON".into(), pairing(true));
        store.consoles.insert("PAIREDOFF".into(), pairing(false));
        let found = vec![
            found_from_host(&host("PAIREDON", true, true)).unwrap(),
            found_from_host(&host("NEWONE", false, false)).unwrap(),
        ];
        let list = merge_list(&found, &store);
        assert_eq!(list.len(), 3);
        assert_eq!((list[0].id.as_str(), list[0].state, list[0].needs_pairing), ("PAIREDON", ConsoleState::On, false));
        assert_eq!((list[1].id.as_str(), list[1].state, list[1].needs_pairing), ("NEWONE", ConsoleState::Standby, true));
        // Paired but silent: still listed, with its stored name.
        assert_eq!(
            list[2],
            ConsoleEntry {
                id: "PAIREDOFF".into(),
                name: "Old name".into(),
                model: "PS4".into(),
                state: ConsoleState::Unknown,
                needs_pairing: false
            }
        );
        // And the paired console's new address and name are noted.
        assert!(remember_hosts(&mut store, &found));
        assert_eq!(store.consoles["PAIREDON"].last_host, "192.168.1.50");
        assert_eq!(store.consoles["PAIREDON"].name, "Living room");
        assert!(!remember_hosts(&mut store, &found), "nothing changes the second time");
        assert_eq!(known_hosts(&store), ["192.168.1.7", "192.168.1.50"]);
        // The address the user gave is asked first.
        assert_eq!(set_manual_host(&mut store, " 192.168.1.99 "), Ok(true));
        assert_eq!(known_hosts(&store), ["192.168.1.99", "192.168.1.7", "192.168.1.50"]);
    }

    /// A console on loopback, as far as the search can tell: answers the search question
    /// the way a console does. Returns its address and what it was asked.
    fn fake_console(reply: &'static str) -> (SocketAddr, mpsc::Receiver<String>) {
        let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = sock.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            sock.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut buf = [0u8; 512];
            while let Ok((n, from)) = sock.recv_from(&mut buf) {
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
                let _ = sock.send_to(reply.as_bytes(), from);
            }
        });
        (addr, rx)
    }

    const PS5_ON: &str = "HTTP/1.1 200 Ok\nhost-id:AABBCCDDEEFF\nhost-type:PS5\nhost-name:Living room\n\
                          host-request-port:997\ndevice-discovery-protocol-version:00030010\n\
                          system-version:09000002\n";

    /// The manual IP path: the console is asked directly and its answer is read, although
    /// another address asked in the same search has nothing listening (which on Windows
    /// makes the next read on the socket fail; that must not end the search).
    #[test]
    fn a_console_asked_directly_is_found_even_next_to_a_closed_port() {
        let (console, asked) = fake_console(PS5_ON);
        // An address where nothing listens: bind to learn a free port, then let go of it.
        let closed = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap();
        let asks = [
            Ask { addr: closed, version: DISCOVERY_PROTOCOL_VERSION_PS4 },
            Ask { addr: console, version: DISCOVERY_PROTOCOL_VERSION_PS5 },
        ];
        let began = Instant::now();
        let found = search_at(Duration::from_secs(5), &asks, &|list| !list.is_empty()).unwrap();
        assert!(began.elapsed() < Duration::from_secs(4), "ends as soon as the console has answered");
        assert_eq!(found.len(), 1);
        let f = &found[0];
        assert_eq!((f.id.as_str(), f.name.as_str(), f.model.as_str()), ("AABBCCDDEEFF", "Living room", "PS5"));
        assert_eq!((f.addr.as_str(), f.state, f.ps5), ("127.0.0.1", DiscoveryHostState::Ready, true));
        // What reached the console is the search question in the PS5 wording.
        let question = asked.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(question, "SRCH * HTTP/1.1\ndevice-discovery-protocol-version:00030010\n\0");
    }

    #[test]
    fn a_search_nobody_answers_ends_on_time_with_an_empty_list() {
        let closed = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap();
        let asks = [Ask { addr: closed, version: DISCOVERY_PROTOCOL_VERSION_PS5 }];
        let began = Instant::now();
        assert_eq!(search_at(Duration::from_millis(700), &asks, &|_| false), Ok(Vec::new()));
        assert!(began.elapsed() >= Duration::from_millis(700) && began.elapsed() < Duration::from_secs(3));
        // Nothing to ask at all is an error with a reason, not a silent empty list.
        assert!(search_at(Duration::from_millis(50), &[], &|_| false).unwrap_err().contains("network"));
    }

    /// Answers that are not from a console (or not usable) are ignored, and a console in
    /// rest mode is told apart from one that is on.
    #[test]
    fn odd_answers_are_ignored_and_rest_mode_is_recognised() {
        let (noise, _) = fake_console("this is not an answer");
        let (resting, _) = fake_console(
            "HTTP/1.1 620 Server Standby\nhost-id:001122334455\nhost-type:PS4\nhost-name:Den\n\
             device-discovery-protocol-version:00020020\nsystem-version:11000000\n",
        );
        let asks = [
            Ask { addr: noise, version: DISCOVERY_PROTOCOL_VERSION_PS5 },
            Ask { addr: resting, version: DISCOVERY_PROTOCOL_VERSION_PS4 },
        ];
        let found = search_at(Duration::from_secs(5), &asks, &|list| !list.is_empty()).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].id.as_str(), found[0].state, found[0].ps5), ("001122334455", DiscoveryHostState::Standby, false));
    }

    /// Bug report "PS5 not found" on a PC with several network connections: the question
    /// goes to every network's own broadcast address and to the address the user typed.
    #[test]
    fn the_search_asks_every_network_and_the_given_address() {
        let nets = [
            LocalNet { addr: Ipv4Addr::new(172, 28, 112, 1), prefix: 20 },
            LocalNet { addr: Ipv4Addr::new(192, 168, 178, 20), prefix: 24 },
            LocalNet { addr: Ipv4Addr::new(127, 0, 0, 1), prefix: 8 },
        ];
        let also = ["192.168.178.33".to_string(), "not an address".to_string(), "192.168.178.33".to_string()];
        let list = asks(&nets, &also);
        assert_eq!(
            asked_addresses(&list),
            ["255.255.255.255", "192.168.178.33", "172.28.127.255", "192.168.178.255"]
        );
        // Each address is asked in both wordings, on the port of that console generation.
        assert_eq!(list.len(), 8);
        assert_eq!(list[2], Ask { addr: "192.168.178.33:987".parse().unwrap(), version: DISCOVERY_PROTOCOL_VERSION_PS4 });
        assert_eq!(list[3], Ask { addr: "192.168.178.33:9302".parse().unwrap(), version: DISCOVERY_PROTOCOL_VERSION_PS5 });
        // No networks known (Windows didn't say): the general broadcast alone, as before.
        assert_eq!(asked_addresses(&asks(&[], &[])), ["255.255.255.255"]);
        // Never an endless list.
        let many: Vec<String> = (0..200).map(|i| format!("10.0.{i}.1")).collect();
        assert_eq!(asks(&[], &many).len(), MAX_ASKED * 2);
    }

    #[test]
    fn the_console_address_must_be_one_ipv4_address() {
        let mut store = Store::default();
        assert_eq!(set_manual_host(&mut store, "192.168.1.50"), Ok(true));
        assert_eq!(set_manual_host(&mut store, " 192.168.1.50\n"), Ok(false));
        assert_eq!(store.manual_host(), Some(Ipv4Addr::new(192, 168, 1, 50)));
        for bad in ["ps5", "192.168.1", "192.168.1.256", "192.168.1.50:9302", "fe80::1", "255.255.255.255", "0.0.0.0", "224.0.0.1", "http://192.168.1.50"] {
            assert!(set_manual_host(&mut store, bad).is_err(), "{bad:?}");
        }
        assert_eq!(store.manual_host(), Some(Ipv4Addr::new(192, 168, 1, 50)), "a bad entry changes nothing");
        assert_eq!(set_manual_host(&mut store, "  "), Ok(true), "empty forgets it");
        assert_eq!(store.manual_host(), None);
        // A file edited by hand into nonsense counts as not set.
        store.manual_host = Some("nonsense".into());
        assert_eq!(store.manual_host(), None);
        assert!(known_hosts(&store).is_empty());
    }

    #[test]
    fn what_xmouse_sends_with_the_list_request_is_remembered() {
        let mut store = Store::default();
        let extra = BTreeMap::from([
            ("account_id".to_string(), "1234567890123456789".to_string()),
            ("host".to_string(), "192.168.1.50".to_string()),
        ]);
        assert_eq!(remember_extra(&mut store, &extra), (true, Vec::new()));
        assert_eq!(store.account(), Some(1234567890123456789u64.to_le_bytes()));
        assert_eq!(store.manual_host(), Some(Ipv4Addr::new(192, 168, 1, 50)));
        assert_eq!(remember_extra(&mut store, &extra), (false, Vec::new()), "nothing new the second time");
        // An older XMouse sends nothing: nothing changes, nothing is forgotten.
        assert_eq!(remember_extra(&mut store, &BTreeMap::new()), (false, Vec::new()));
        assert!(store.account().is_some() && store.manual_host().is_some());
        // Things that can't be used are reported and leave what was stored alone.
        let bad = BTreeMap::from([
            ("account_id".to_string(), "Cool_Gamer-99".to_string()),
            ("host".to_string(), "my-ps5".to_string()),
        ]);
        let (changed, notes) = remember_extra(&mut store, &bad);
        assert!(!changed);
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0], account::NOT_AN_ACCOUNT_ID);
        assert_eq!(store.account(), Some(1234567890123456789u64.to_le_bytes()));
        // An empty address means the user removed it.
        let cleared = BTreeMap::from([("host".to_string(), String::new())]);
        assert_eq!(remember_extra(&mut store, &cleared), (true, Vec::new()));
        assert_eq!(store.manual_host(), None);
    }

    #[test]
    fn a_wake_up_goes_everywhere_the_console_might_be() {
        let mut store = Store::default();
        set_manual_host(&mut store, "192.168.1.99").unwrap();
        let nets = [LocalNet { addr: Ipv4Addr::new(192, 168, 1, 20), prefix: 24 }];
        assert_eq!(
            wake_hosts(&pairing(true), &store, &nets),
            ["192.168.1.7", "192.168.1.99", "255.255.255.255", "192.168.1.255"]
        );
        let mut never_seen = pairing(true);
        never_seen.last_host.clear();
        assert_eq!(wake_hosts(&never_seen, &Store::default(), &[]), ["255.255.255.255"]);
    }

    #[test]
    fn a_ps5_is_always_paired_as_a_ps5() {
        let ps5 = found_from_host(&host("AABB", true, true)).unwrap();
        assert_eq!(pairing_target(&ps5), Target::Ps5_1);
        let ps4 = found_from_host(&host("AABB", true, false)).unwrap();
        assert_eq!(pairing_target(&ps4), Target::Ps4_10);
        // A PS5 whose version number reads like an older system's, or like nothing at all.
        for version in ["07000001", "00000000", "", "abc"] {
            let mut h = host("AABB", true, true);
            h.system_version = Some(version.into());
            let f = found_from_host(&h).unwrap();
            assert_eq!(pairing_target(&f), Target::Ps5_1, "{version:?}");
        }
        // A PS4 on old system software keeps the exchange that software speaks.
        let mut h = host("AABB", true, false);
        h.system_version = Some("07000001".into());
        assert_eq!(pairing_target(&found_from_host(&h).unwrap()), Target::Ps4_9);
        h.system_version = None;
        assert_eq!(pairing_target(&found_from_host(&h).unwrap()), Target::Ps4_10);
    }

    #[test]
    fn pins_are_eight_digits_however_they_are_typed() {
        assert_eq!(parse_pin("12345678"), Ok(12345678));
        assert_eq!(parse_pin("1234 5678"), Ok(12345678));
        assert_eq!(parse_pin(" 1234-5678 "), Ok(12345678));
        assert_eq!(parse_pin("00000042"), Ok(42));
        assert_eq!(parse_pin("1234\u{a0}5678\r\n"), Ok(12345678), "pasted with odd spaces");
        for bad in ["", "1234567", "123456789", "1234567a", "+1234567", "١٢٣٤٥٦٧٨", "12345678\n9"] {
            assert!(parse_pin(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_account_id_comes_from_the_request_or_from_the_store() {
        let none = BTreeMap::new();
        let mut store = Store::default();
        let e = account_for_pairing(&mut store, &none).unwrap_err();
        assert!(e.contains("--set-account") && e.contains("More > PSN account ID"), "{e}");
        // An empty value counts as not given.
        let empty = BTreeMap::from([("account_id".to_string(), "  ".to_string())]);
        assert!(account_for_pairing(&mut store, &empty).is_err());
        // Given in the request: used and remembered.
        let given = BTreeMap::from([("account_id".to_string(), "0102030405060708".to_string())]);
        assert_eq!(account_for_pairing(&mut store, &given), Ok(([1, 2, 3, 4, 5, 6, 7, 8], true)));
        assert_eq!(account_for_pairing(&mut store, &given), Ok(([1, 2, 3, 4, 5, 6, 7, 8], false)));
        // Now the stored one serves requests that bring none.
        assert_eq!(account_for_pairing(&mut store, &none), Ok(([1, 2, 3, 4, 5, 6, 7, 8], false)));
        // A broken one in the request is an error, not silently replaced by the stored one.
        let broken = BTreeMap::from([("account_id".to_string(), "nonsense".to_string())]);
        assert!(account_for_pairing(&mut store, &broken).is_err());
    }

    #[test]
    fn pair_and_wake_refuse_bad_requests_before_touching_the_network() {
        let dir = store::test_dir("pair-refuse");
        let none = BTreeMap::new();
        assert_eq!(pair(&dir, "bad id!", "12345678", &none).unwrap_err(), "Unknown console.");
        assert!(pair(&dir, "AABB", "12345678", &none).unwrap_err().contains("account ID"));
        let with_account = BTreeMap::from([("account_id".to_string(), "ASNFZ4mrze8=".to_string())]);
        assert!(pair(&dir, "AABB", "12", &with_account).unwrap_err().contains("PIN"));
        // The account ID from that request was remembered even though pairing went no further.
        assert_eq!(Store::load(&dir).0.account(), Some([0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]));
        assert_eq!(wake(&dir, "..").unwrap_err(), "Unknown console.");
        assert!(wake(&dir, "AABB").unwrap_err().contains("not paired"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_wake_credential_is_the_key_text_read_as_hex() {
        assert_eq!(wake_credential(b"4f6a2b1c\0\0\0\0\0\0\0\0"), Some(0x4f6a2b1c));
        assert_eq!(wake_credential(b"0000000a\0\0\0\0\0\0\0\0"), Some(10));
        assert_eq!(wake_credential(b"ffffffffffffffff"), Some(u64::MAX));
        assert_eq!(wake_credential(&[0; 16]), None);
        assert_eq!(wake_credential(b"not hex!\0\0\0\0\0\0\0\0"), None);
        assert_eq!(wake_credential(b"+f6a2b1c\0\0\0\0\0\0\0\0"), None);
        assert_eq!(wake_credential(&[0xff; 16]), None);
    }
}
