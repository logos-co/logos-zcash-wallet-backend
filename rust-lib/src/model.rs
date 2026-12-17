//! Backend state that needs no Logos: tracked core jobs, the active network, which
//! network's servers are checked, and amount formatting.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

pub const NETWORKS: &[&str] = &["mainnet", "testnet"];

/// A local test chain, offered only with a `regtest.json` in the persistence directory, as
/// the wallet core and the node module require too.
pub const REGTEST: &str = "regtest";

/// The networks on offer; `regtest` says whether a test harness enabled it.
pub fn networks(regtest: bool) -> Vec<&'static str> {
    let mut out = NETWORKS.to_vec();
    if regtest {
        out.push(REGTEST);
    }
    out
}

pub fn is_network(n: &str, regtest: bool) -> bool {
    networks(regtest).contains(&n)
}

/// A core job this backend started. The UI only ever sees the backend's own id,
/// so a job id that crosses the event plane authorises nothing.
#[derive(Debug, Clone)]
pub struct TrackedJob {
    pub kind: String,
    pub core_id: String,
    pub receipt: String,
    pub state: String,
    pub result: Value,
    pub error: String,
    pub misses: u32,
}

#[derive(Default)]
pub struct Jobs {
    next: u64,
    pub map: HashMap<String, TrackedJob>,
}

impl Jobs {
    pub fn track(&mut self, kind: &str, core_id: &str, receipt: &str) -> String {
        self.next += 1;
        let id = format!("b{}", self.next);
        self.map.insert(
            id.clone(),
            TrackedJob {
                kind: kind.into(),
                core_id: core_id.into(),
                receipt: receipt.into(),
                state: "queued".into(),
                result: Value::Null,
                error: String::new(),
                misses: 0,
            },
        );
        id
    }

    pub fn status(&self, id: &str) -> Value {
        match self.map.get(id) {
            None => json!({"ok": false, "error": "unknown job"}),
            Some(j) => {
                let mut v = json!({"ok": true, "jobId": id, "kind": j.kind, "state": j.state});
                if j.state == "done" {
                    v["result"] = j.result.clone();
                }
                if j.state == "failed" || j.state == "cancelled" {
                    v["error"] = json!(j.error);
                }
                v
            }
        }
    }

    pub fn pending(&self) -> Vec<(String, TrackedJob)> {
        self.map
            .iter()
            .filter(|(_, j)| j.state == "queued" || j.state == "running")
            .map(|(k, j)| (k.clone(), j.clone()))
            .collect()
    }
}

const ZAT_PER_ZEC: u64 = 100_000_000;

/// Zatoshis as a ZEC decimal string with trailing zeros trimmed: 123450000 → "1.2345".
pub fn format_zec(zat: u64) -> String {
    let whole = zat / ZAT_PER_ZEC;
    let frac = zat % ZAT_PER_ZEC;
    if frac == 0 {
        return whole.to_string();
    }
    let f = format!("{frac:08}");
    format!("{whole}.{}", f.trim_end_matches('0'))
}

/// A ZEC decimal string as zatoshis. At most 8 decimals; no signs, no exponents.
pub fn parse_zec(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (w, f) = s.split_once('.').unwrap_or((s, ""));
    if w.is_empty() && f.is_empty() || !w.chars().all(|c| c.is_ascii_digit()) || !f.chars().all(|c| c.is_ascii_digit()) {
        return Err("not a ZEC amount".into());
    }
    if f.len() > 8 {
        return Err("at most 8 decimal places".into());
    }
    let whole: u64 = if w.is_empty() { 0 } else { w.parse().map_err(|_| "amount too large".to_string())? };
    let frac: u64 = format!("{f:0<8}").parse().map_err(|_| "not a ZEC amount".to_string())?;
    whole
        .checked_mul(ZAT_PER_ZEC)
        .and_then(|z| z.checked_add(frac))
        .filter(|z| *z <= 21_000_000 * ZAT_PER_ZEC)
        .ok_or_else(|| "more than the ZEC supply".into())
}

/// A core reply is `{ ok, result }` or `{ ok:false, error }`; take the result.
pub fn unwrap_core(v: &Value) -> Result<Value, String> {
    match v.get("ok").and_then(Value::as_bool) {
        Some(true) => Ok(v.get("result").cloned().unwrap_or_else(|| v.clone())),
        Some(false) => Err(v.get("error").and_then(Value::as_str).unwrap_or("wallet core error").to_string()),
        None => Err("unexpected reply from the wallet core".into()),
    }
}

/// The local nodes' routes, reached over Logos IPC.
pub const LOCAL_NODE_URL: &str = "logos://zebrad_module";
pub const ZAKURA_NODE_URL: &str = "logos://zakurad_module";

pub fn is_local_node_url(url: &str) -> bool {
    matches!(url, LOCAL_NODE_URL | ZAKURA_NODE_URL)
}

/// The node module's route table in the shape the core's jobs take: its proxy, sync servers
/// and broadcast servers as they are, regtest's `direct`, active local node, and hybrid pruned
/// fallback lists included. Only a route to a non-local server needs the proxy.
pub fn core_routes(table: &Value) -> Result<Value, String> {
    let t = unwrap_core(table)?;
    let urls = |class: &str| -> Vec<String> {
        t.get(class)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|s| s.get("url").and_then(Value::as_str).map(String::from)).collect())
            .unwrap_or_default()
    };
    let servers = urls("sync");
    if servers.is_empty() {
        return Err("no server is enabled".into());
    }
    // An absent class means the sync servers; a present, empty one means nowhere.
    let broadcast = t.get("broadcast").map(|_| urls("broadcast"));
    let fallback_sync = urls("fallbackSync");
    let fallback_details = urls("fallbackDetails");
    let fallback_taddr = urls("fallbackTaddr");
    let proxy = t.get("proxy").and_then(Value::as_str).unwrap_or("");
    let any_remote = servers
        .iter()
        .chain(broadcast.iter().flatten())
        .chain(&fallback_sync)
        .chain(&fallback_details)
        .chain(&fallback_taddr)
        .any(|u| !is_local_node_url(u));
    if proxy.is_empty() && any_remote {
        return Err("no proxy is set".into());
    }
    let mut out = json!({"proxy": proxy, "servers": servers});
    if let Some(b) = broadcast {
        out["broadcast"] = json!(b);
    }
    if t.get("localPruned").and_then(Value::as_bool) == Some(true) {
        out["localPruned"] = json!(true);
        if let Some(h) = t.get("lowestRetainedHeight").and_then(Value::as_u64) {
            out["lowestRetainedHeight"] = json!(h);
        }
        if !fallback_sync.is_empty() {
            out["fallbackSync"] = json!(fallback_sync);
        }
        if !fallback_details.is_empty() {
            out["fallbackDetails"] = json!(fallback_details);
        }
        if !fallback_taddr.is_empty() {
            out["fallbackTaddr"] = json!(fallback_taddr);
        }
    }
    // Servers the user set to skip Tor: the core reaches them without the proxy.
    if let Some(d) = t.get("direct").and_then(Value::as_array).filter(|d| !d.is_empty()) {
        out["direct"] = json!(d);
    }
    // Tor for what identifies you: the classes that go direct, where lookups go, and who runs each server.
    if let Some(d) = t.get("directFor").and_then(Value::as_array).filter(|d| !d.is_empty()) {
        out["directFor"] = json!(d);
        for class in ["details", "taddr"] {
            if t.get(class).is_some() {
                out[class] = json!(urls(class));
            }
        }
        let mut operators = serde_json::Map::new();
        for class in ["sync", "tip", "details", "taddr", "broadcast", "mempool"] {
            for r in t.get(class).and_then(Value::as_array).into_iter().flatten() {
                if let (Some(url), Some(op)) = (r.get("url").and_then(Value::as_str), r.get("operator").and_then(Value::as_str)) {
                    operators.insert(url.into(), json!(op));
                }
            }
        }
        out["operators"] = Value::Object(operators);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zec_amounts() {
        assert_eq!(format_zec(123_450_000), "1.2345");
        assert_eq!(format_zec(100_000_000), "1");
        assert_eq!(format_zec(1), "0.00000001");
        assert_eq!(parse_zec("1.2345").unwrap(), 123_450_000);
        assert_eq!(parse_zec(".5").unwrap(), 50_000_000);
        assert_eq!(parse_zec("0.00000001").unwrap(), 1);
        assert!(parse_zec("0.000000001").is_err());
        assert!(parse_zec("-1").is_err());
        assert!(parse_zec("1e3").is_err());
        assert!(parse_zec("21000001").is_err());
        assert!(parse_zec("").is_err());
    }

    #[test]
    fn regtest_only_when_enabled() {
        assert!(is_network("mainnet", false) && is_network("testnet", false));
        assert!(!is_network("regtest", false) && !is_network("main", true));
        assert!(is_network("regtest", true));
        assert_eq!(networks(false), ["mainnet", "testnet"]);
        assert_eq!(networks(true), ["mainnet", "testnet", "regtest"]);
    }

    #[test]
    fn routes_pass_through_unchanged() {
        let regtest = json!({"ok": true, "network": "regtest", "proxy": "direct", "proxyRequired": false, "crossCheck": true,
            "sync": [{"id": "lwd0", "url": "http://127.0.0.1:29061", "operator": "a"}, {"id": "lwd1", "url": "http://127.0.0.1:29063", "operator": "b"}],
            "tip": [{"id": "lwd0", "url": "http://127.0.0.1:29061", "operator": "a"}]});
        let want = json!({"proxy": "direct", "servers": ["http://127.0.0.1:29061", "http://127.0.0.1:29063"]});
        assert_eq!(core_routes(&regtest).unwrap(), want);
        let tor = json!({"ok": true, "proxy": "socks5h://127.0.0.1:9050", "sync": [{"url": "https://zec.rocks:443"}]});
        assert_eq!(core_routes(&tor).unwrap(), json!({"proxy": "socks5h://127.0.0.1:9050", "servers": ["https://zec.rocks:443"]}));
        assert_eq!(core_routes(&json!({"ok": false, "error": "no proxy is set"})).unwrap_err(), "no proxy is set");
        assert_eq!(core_routes(&json!({"ok": true, "proxy": "direct", "sync": []})).unwrap_err(), "no server is enabled");
        // The local node: reads over IPC, broadcasts over Tor, or the node alone with no proxy.
        let local = json!({"url": LOCAL_NODE_URL});
        let mixed = json!({"ok": true, "proxy": "socks5h://127.0.0.1:9050", "sync": [local], "broadcast": [{"url": "https://zec.rocks:443"}]});
        assert_eq!(core_routes(&mixed).unwrap()["broadcast"], json!(["https://zec.rocks:443"]));
        let alone = json!({"ok": true, "proxy": "", "sync": [local], "broadcast": [local]});
        assert_eq!(core_routes(&alone).unwrap(), json!({"proxy": "", "servers": [LOCAL_NODE_URL], "broadcast": [LOCAL_NODE_URL]}));
        let no_proxy = json!({"ok": true, "proxy": "", "sync": [local], "broadcast": [{"url": "https://zec.rocks:443"}]});
        assert_eq!(core_routes(&no_proxy).unwrap_err(), "no proxy is set");
        assert_eq!(core_routes(&json!({"ok": true, "proxy": "", "sync": [local], "broadcast": []})).unwrap()["broadcast"], json!([]));
        // Servers the user set to skip Tor go along; an empty list stays out.
        let some = json!({"ok": true, "proxy": "socks5h://127.0.0.1:9050", "sync": [{"url": "https://zec.rocks:443"}],
                          "direct": ["https://zec.rocks:443"]});
        assert_eq!(core_routes(&some).unwrap()["direct"], json!(["https://zec.rocks:443"]));
        let none = json!({"ok": true, "proxy": "socks5h://127.0.0.1:9050", "sync": [{"url": "https://zec.rocks:443"}], "direct": []});
        assert!(core_routes(&none).unwrap().get("direct").is_none());
    }

    #[test]
    fn own_node_routes_reach_the_core_without_a_split() {
        // The local node sending through servers: the node module names no direct class or server,
        // so the core sends, checks and cross-checks through Tor in every mode.
        let local = json!({"url": LOCAL_NODE_URL, "operator": "local"});
        let rocks = json!({"url": "https://zec.rocks:443", "operator": "zec.rocks"});
        for mode in ["all", "identifying", "none"] {
            let t = json!({"ok": true, "proxy": "tor", "torUse": mode, "directFor": [], "direct": [],
                           "sync": [local], "tip": [local], "details": [local], "taddr": [local], "broadcast": [rocks]});
            assert_eq!(core_routes(&t).unwrap(),
                       json!({"proxy": "tor", "servers": [LOCAL_NODE_URL], "broadcast": ["https://zec.rocks:443"]}), "{mode}");
        }
        // The user's own server with its Tor switch off: direct, and nothing else to split.
        let own = json!({"url": "https://node.example.com:9067", "operator": "own"});
        let t = json!({"ok": true, "proxy": "tor", "torUse": "identifying", "directFor": [], "direct": ["https://node.example.com:9067"],
                       "sync": [own], "broadcast": [own]});
        assert_eq!(core_routes(&t).unwrap(), json!({"proxy": "tor", "servers": ["https://node.example.com:9067"],
                                                    "broadcast": ["https://node.example.com:9067"], "direct": ["https://node.example.com:9067"]}));
    }

    #[test]
    fn identifying_routes_carry_classes_lookups_and_operators() {
        let (a, b) = (json!({"url": "https://a.example:443", "operator": "A"}), json!({"url": "https://b.example:443", "operator": "B"}));
        let table = json!({"ok": true, "proxy": "tor", "torUse": "identifying", "directFor": ["sync", "tip"],
            "sync": [a, b], "tip": [a], "details": [b], "taddr": [a, b], "broadcast": [b, a], "direct": []});
        assert_eq!(
            core_routes(&table).unwrap(),
            json!({"proxy": "tor", "servers": ["https://a.example:443", "https://b.example:443"],
                   "broadcast": ["https://b.example:443", "https://a.example:443"], "directFor": ["sync", "tip"],
                   "details": ["https://b.example:443"], "taddr": ["https://a.example:443", "https://b.example:443"],
                   "operators": {"https://a.example:443": "A", "https://b.example:443": "B"}})
        );
        // Everything over Tor, or nothing: the older shape, which any core reads.
        for mode in ["all", "none"] {
            let t = json!({"ok": true, "proxy": "tor", "torUse": mode, "directFor": [], "sync": [a], "details": [a], "taddr": [a]});
            assert_eq!(core_routes(&t).unwrap(), json!({"proxy": "tor", "servers": ["https://a.example:443"]}));
        }
    }

    #[test]
    fn job_status_hides_core_receipts() {
        let mut j = Jobs::default();
        let id = j.track("open_wallet", "j1", "secret-receipt");
        let s = j.status(&id).to_string();
        assert!(!s.contains("secret-receipt") && !s.contains("\"j1\""));
        assert_eq!(j.pending().len(), 1);
    }

    #[test]
    fn zakura_local_and_hybrid_pruned_fallbacks_pass_through() {
        let local = json!({"url": ZAKURA_NODE_URL, "operator": "local"});
        let rocks = json!({"url": "https://zec.rocks:443", "operator": "zec.rocks"});
        let t = json!({
            "ok": true,
            "proxy": "tor",
            "sync": [local],
            "broadcast": [rocks],
            "localPruned": true,
            "lowestRetainedHeight": 440_000,
            "fallbackSync": [rocks],
            "fallbackDetails": [rocks],
            "fallbackTaddr": [rocks],
        });
        let got = core_routes(&t).unwrap();
        assert_eq!(got["servers"], json!([ZAKURA_NODE_URL]));
        assert_eq!(got["localPruned"], true);
        assert_eq!(got["lowestRetainedHeight"], 440_000);
        assert_eq!(got["fallbackSync"], json!(["https://zec.rocks:443"]));
        assert_eq!(got["fallbackDetails"], json!(["https://zec.rocks:443"]));
        assert_eq!(got["fallbackTaddr"], json!(["https://zec.rocks:443"]));

        // Local-only Zakura with no proxy and no fallback works; remote fallback without proxy is refused.
        let standalone = json!({"ok": true, "proxy": "", "sync": [local], "broadcast": [local], "localPruned": true});
        assert!(core_routes(&standalone).is_ok());
        let no_proxy_fb = json!({"ok": true, "proxy": "", "sync": [local], "broadcast": [local],
                                 "localPruned": true, "fallbackSync": [rocks]});
        assert_eq!(core_routes(&no_proxy_fb).unwrap_err(), "no proxy is set");
    }
}

/// One send, from request to settlement. Only one may be open per wallet.
#[derive(Debug, Clone)]
pub struct Send {
    pub requester: String,
    pub state: String,
    pub created: std::time::Instant,
    pub previewed_at: Option<std::time::Instant>,
    pub proposal_id: String,
    pub preview: Value,
    pub job: Option<String>,
    pub result: Value,
    pub error: String,
}

pub const PREVIEW_TTL_SECS: u64 = 120;

#[derive(Default)]
pub struct Sends {
    next: u64,
    pub map: HashMap<String, Send>,
}

impl Sends {
    /// The open send, if any: anything not yet settled.
    pub fn open(&self) -> Option<&str> {
        self.map
            .iter()
            .find(|(_, s)| matches!(s.state.as_str(), "preparing" | "previewed" | "signing"))
            .map(|(k, _)| k.as_str())
    }

    pub fn add(&mut self, requester: &str, job: &str) -> String {
        self.next += 1;
        let id = format!("s{}", self.next);
        self.map.insert(
            id.clone(),
            Send {
                requester: requester.into(),
                state: "preparing".into(),
                created: std::time::Instant::now(),
                previewed_at: None,
                proposal_id: String::new(),
                preview: Value::Null,
                job: Some(job.into()),
                result: Value::Null,
                error: String::new(),
            },
        );
        id
    }

    /// Previews older than the TTL fail; returns the ids that changed.
    pub fn expire(&mut self) -> Vec<String> {
        let mut changed = vec![];
        for (id, s) in self.map.iter_mut() {
            if s.state == "previewed" && s.previewed_at.is_some_and(|t| t.elapsed().as_secs() > PREVIEW_TTL_SECS) {
                s.state = "expired".into();
                s.error = "the preview expired before approval".into();
                changed.push(id.clone());
            }
        }
        changed
    }

    pub fn status(&self, id: &str) -> Value {
        match self.map.get(id) {
            None => json!({"ok": false, "error": "unknown send"}),
            Some(s) => json!({
                "ok": true, "requestId": id, "state": s.state, "requester": s.requester,
                "preview": s.preview, "result": s.result, "error": s.error,
                "ttlSecs": s.previewed_at.map(|t| PREVIEW_TTL_SECS.saturating_sub(t.elapsed().as_secs())),
            }),
        }
    }
}

#[cfg(test)]
mod send_tests {
    use super::*;

    #[test]
    fn one_open_send() {
        let mut s = Sends::default();
        assert!(s.open().is_none());
        let id = s.add("some_dapp", "b1");
        assert_eq!(s.open(), Some(id.as_str()));
        s.map.get_mut(&id).unwrap().state = "sent".into();
        assert!(s.open().is_none());
    }

    #[test]
    fn previews_expire() {
        let mut s = Sends::default();
        let id = s.add("x", "b1");
        let e = s.map.get_mut(&id).unwrap();
        e.state = "previewed".into();
        e.previewed_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(PREVIEW_TTL_SECS + 1));
        assert_eq!(s.expire(), vec![id.clone()]);
        assert_eq!(s.status(&id)["state"], "expired");
    }
}

/// How long `watch_servers(true)` lasts: the app renews it while it shows the servers.
pub const SHOWN_SECS: u64 = 180;
/// The wait before asking a module that did not answer again.
pub const RETRY_SECS: u64 = 5;

/// Which network's servers the node module checks: the open wallet's; with none open, the
/// active network's while the app shows its servers; otherwise none.
#[derive(Default)]
pub struct Watch {
    /// The open wallet's network, if one is open.
    wallet: Option<String>,
    /// Whether the core's wallet status has been read or reported yet.
    pub known: bool,
    shown_until: Option<Instant>,
    /// What the node module last took.
    taken: Option<String>,
    retry_at: Option<Instant>,
    /// The open wallet's network as the node module last heard it, which locks Use Tor for.
    told_open: Option<Option<String>>,
}

impl Watch {
    /// From a wallet status, `{ open, network }`, read or as `wallet_state_changed` carries it.
    pub fn set_wallet(&mut self, status: &str) {
        let v: Value = serde_json::from_str(status).unwrap_or_default();
        self.wallet = (v["open"] == true).then(|| v["network"].as_str().unwrap_or_default().to_string());
        self.known = true;
    }

    pub fn show(&mut self, on: bool, now: Instant) {
        self.shown_until = on.then(|| now + Duration::from_secs(SHOWN_SECS));
    }

    /// The network whose servers to check now; "" for none.
    pub fn target(&self, active: &str, now: Instant) -> String {
        match &self.wallet {
            Some(n) => n.clone(),
            None if self.shown_until.is_some_and(|t| now < t) => active.into(),
            None => String::new(),
        }
    }

    pub fn may_try(&self, now: Instant) -> bool {
        self.retry_at.map_or(true, |t| now >= t)
    }

    /// The target, if the node module does not have it yet and may be asked now.
    pub fn due(&self, active: &str, now: Instant) -> Option<String> {
        let t = self.target(active, now);
        (self.may_try(now) && self.taken.as_deref() != Some(t.as_str())).then_some(t)
    }

    pub fn took(&mut self, network: String) {
        self.taken = Some(network);
        self.retry_at = None;
    }

    /// The core or the node module did not answer.
    pub fn missed(&mut self, now: Instant) {
        self.retry_at = Some(now + Duration::from_secs(RETRY_SECS));
    }

    /// The `set_wallet_open(network, open)` calls that bring the node module up to date. The
    /// first time, every other network is closed too: the node may have outlived a backend.
    pub fn open_calls(&self, networks: &[&str]) -> Vec<(String, bool)> {
        if !self.known || self.told_open.as_ref() == Some(&self.wallet) {
            return Vec::new();
        }
        let closed: Vec<String> = match &self.told_open {
            None => networks.iter().map(|n| n.to_string()).collect(),
            Some(was) => was.iter().cloned().collect(),
        };
        let mut calls: Vec<(String, bool)> = closed.into_iter().filter(|n| Some(n) != self.wallet.as_ref()).map(|n| (n, false)).collect();
        calls.extend(self.wallet.iter().map(|n| (n.clone(), true)));
        calls
    }

    pub fn open_wallet(&self) -> Option<String> {
        self.wallet.clone()
    }

    pub fn told_open(&mut self, wallet: Option<String>) {
        self.told_open = Some(wallet);
    }
}

#[cfg(test)]
mod watch_tests {
    use super::*;

    #[test]
    fn the_open_wallet_or_the_shown_servers() {
        let (mut w, now) = (Watch::default(), Instant::now());
        // No wallet open and the servers not shown: none is checked.
        assert_eq!(w.target("testnet", now), "");
        w.show(true, now);
        assert_eq!(w.target("testnet", now), "testnet");
        // Showing ends by itself unless the app renews it.
        assert_eq!(w.target("testnet", now + Duration::from_secs(SHOWN_SECS)), "");
        w.set_wallet(r#"{"open": true, "network": "regtest"}"#);
        assert_eq!(w.target("testnet", now), "regtest");
        w.show(false, now);
        assert_eq!(w.target("testnet", now), "regtest");
        w.set_wallet(r#"{"open": false}"#);
        assert_eq!(w.target("testnet", now), "");
    }

    #[test]
    fn the_node_hears_which_wallet_is_open() {
        let mut w = Watch::default();
        let nets = ["mainnet", "testnet"];
        assert_eq!(w.open_calls(&nets), [], "nothing until the wallet status is known");
        w.set_wallet(r#"{"open": false}"#);
        assert_eq!(w.open_calls(&nets), [("mainnet".into(), false), ("testnet".into(), false)]);
        w.told_open(w.open_wallet());
        assert_eq!(w.open_calls(&nets), []);
        w.set_wallet(r#"{"open": true, "network": "testnet"}"#);
        assert_eq!(w.open_calls(&nets), [("testnet".into(), true)]);
        w.told_open(w.open_wallet());
        w.set_wallet(r#"{"open": true, "network": "mainnet"}"#);
        assert_eq!(w.open_calls(&nets), [("testnet".into(), false), ("mainnet".into(), true)]);
        w.told_open(w.open_wallet());
        w.set_wallet(r#"{"open": false}"#);
        assert_eq!(w.open_calls(&nets), [("mainnet".into(), false)]);
        // A backend that starts with a wallet already open.
        let mut fresh = Watch::default();
        fresh.set_wallet(r#"{"open": true, "network": "testnet"}"#);
        assert_eq!(fresh.open_calls(&nets), [("mainnet".into(), false), ("testnet".into(), true)]);
    }

    #[test]
    fn asked_until_taken_and_not_too_often() {
        let (mut w, now) = (Watch::default(), Instant::now());
        assert_eq!(w.due("mainnet", now).as_deref(), Some(""));
        w.missed(now);
        assert_eq!(w.due("mainnet", now), None);
        let later = now + Duration::from_secs(RETRY_SECS);
        assert_eq!(w.due("mainnet", later).as_deref(), Some(""));
        w.took(String::new());
        assert_eq!(w.due("mainnet", later), None);
        w.show(true, later);
        assert_eq!(w.due("mainnet", later).as_deref(), Some("mainnet"));
    }
}
