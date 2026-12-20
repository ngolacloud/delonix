//! The wait for the product's own `ready` check (ADR-0144 D2.5, phase P4).
//!
//! `vm create --wait` answers "the GUEST answered". That is not the question
//! `delonix appliance` is asked. A guest that answers is a guest whose kernel
//! booted; the product on it may still be unpacking a database. Phase P3
//! shipped the verb saying so in so many words — "the product itself was not
//! checked" — and this module is what lets the summary stop saying it.
//!
//! Everything here is **pure**: the plan is decided before a single packet is
//! sent, and the probing itself lives in `appliance.rs`, where the host is.
//! That split is what makes the three measured traps below testable.
//!
//! ## The three traps, each measured in ADR-0145 C0 (2026-12-19)
//!
//! 1. **A TCP connect through `--publish` proves nothing on Cloud
//!    Hypervisor.** The forwarder accepts on the host side whether or not the
//!    guest listens: 443, 80 and 22 all "connected" on an OPNsense that was
//!    still sitting in its firmware. So a `ready: tcp:<port>` reached through
//!    a forwarder is reported as UNPROVABLE rather than answered — the one
//!    thing this verb exists to never do is repeat a claim it did not check.
//! 2. **One answer is not ready.** wazuh answered 302 on 443 at 217 s and
//!    seconds later was not listening at all: its first boot was still
//!    restarting the dashboard. So `ready` needs the answer to HOLD —
//!    [`STABLE_ANSWERS`] of them in a row, [`STABLE_GAP`] apart, and any
//!    failure in between puts the count back to zero.
//! 3. **Time to ready varies by a factor of 5 or 6 on this host** (glpi
//!    63–343 s, wazuh 133–840 s over four runs each). A timeout written from
//!    one run would be wrong, so the default is not a measurement of a good
//!    run — see [`DEFAULT_READY_TIMEOUT`].

use std::time::Duration;

/// Answers in a row that make `ready`, from trap 2 above. Three and not two:
/// the measured failure was an answer followed by silence, and two answers
/// [`STABLE_GAP`] apart would have been satisfied by the 302 at 217 s plus one
/// more before the dashboard restarted.
pub(crate) const STABLE_ANSWERS: u32 = 3;

/// The gap between those answers. Short on purpose: it is paid by every
/// appliance that boots cleanly, and the point is to catch a service that is
/// about to restart, not to outlast a long outage.
pub(crate) const STABLE_GAP: Duration = Duration::from_secs(2);

/// The wait's budget when the contract declares no `ready-timeout`. None of
/// the 11 published tags declares one — the owner's decision of 2026-12-19 was
/// that `ready-timeout` arrives with this phase, measured per image — so this
/// default is what every published appliance gets today.
///
/// 900 s is ADR-0145 D2's own example, and it is above the worst case C0
/// measured (wazuh, 840 s) rather than above a typical one. It is deliberately
/// NOT the average: a timeout that fires on a slow-but-fine boot destroys the
/// one thing `--wait` is for, while a generous one only costs a person who was
/// going to wait anyway the choice of pressing Ctrl-C.
pub(crate) const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(900);

/// What this run will do about the contract's `ready`, decided before the
/// first packet.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    /// Ask the product itself, over HTTP(S), on a host port this run
    /// published. `port` is the contract's own name for it, so the spinner
    /// can say `waiting for https:web` in the contract's words.
    Ask { url: String, port: String },
    /// The contract declares a check this host cannot turn into proof.
    Unprovable { port: String, why: Unprovable },
    /// The image declares no `ready` at all: `vm create --wait` is the whole
    /// of what can be waited for, and the summary already says so.
    NotDeclared,
    /// The person asked not to wait (`--no-wait-ready`). Its own variant and
    /// not a reuse of [`Plan::NotDeclared`]: an image that DOES declare a
    /// check has not stopped declaring it because someone skipped the wait,
    /// and a plan that said otherwise would be a small lie told in the one
    /// place this verb is about not telling them.
    Skipped,
}

/// Why a declared check cannot be proved from here.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Unprovable {
    /// Trap 1: a TCP connect that a publish forwarder answers.
    TcpThroughForwarder,
    /// This run published no host path to the named port — `--no-publish`, a
    /// `--publish` the person chose themselves, or a `ready` that names a port
    /// other than the one published.
    NoHostPath,
}

/// Decides the plan. **Pure.**
///
/// `published` is `(name, host port)` of the one port this run published, as
/// `publish_plan` decided it; `None` when it published none.
pub(crate) fn plan(ready: Option<&str>, published: Option<(&str, u16)>) -> Plan {
    let Some(ready) = ready else {
        return Plan::NotDeclared;
    };
    // The contract has already been validated by `appliance_contract::check`,
    // so a shape that does not parse here is a contract this build never
    // accepted. Treated as "declares nothing I can act on" rather than
    // panicking on data that came off a registry.
    let mut it = ready.splitn(3, ':');
    let (Some(scheme), Some(port)) = (it.next(), it.next()) else {
        return Plan::NotDeclared;
    };
    let path = it.next().unwrap_or("/");
    let reachable = published.filter(|(name, _)| *name == port);
    match (scheme, reachable) {
        // Trap 1: the forwarder would answer for the guest.
        ("tcp", _) => Plan::Unprovable {
            port: port.to_string(),
            why: Unprovable::TcpThroughForwarder,
        },
        ("http" | "https", Some((_, host))) => Plan::Ask {
            url: format!("{scheme}://127.0.0.1:{host}{path}"),
            port: port.to_string(),
        },
        ("http" | "https", None) => Plan::Unprovable {
            port: port.to_string(),
            why: Unprovable::NoHostPath,
        },
        _ => Plan::NotDeclared,
    }
}

/// The run of consecutive answers after one probe. **Pure.** A failure puts it
/// back to zero, which is the whole of trap 2: the count is a run, never a
/// total.
pub(crate) fn tally(run: u32, answered: bool) -> u32 {
    match answered {
        true => run.saturating_add(1),
        false => 0,
    }
}

/// Whether a run of answers is enough to call the product ready.
pub(crate) fn settled(run: u32) -> bool {
    run >= STABLE_ANSWERS
}

/// An answer the check accepts: the ADR's rule is "below 500" (ADR-0145 D2),
/// so a 302 to a login page counts and a 503 from a proxy in front of a
/// service that has not started does not.
pub(crate) fn answered(status: u16) -> bool {
    status < 500
}

/// The budget for the wait: the flag a person typed wins, then the contract's
/// own measured `ready-timeout`, then [`DEFAULT_READY_TIMEOUT`]. **Pure.**
pub(crate) fn budget(contract: Option<&str>, flag: Option<u64>) -> Duration {
    if let Some(secs) = flag {
        return Duration::from_secs(secs);
    }
    contract
        .and_then(|v| v.strip_suffix('s'))
        .and_then(|n| n.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_READY_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_declared_http_check_on_a_published_port_is_asked() {
        assert_eq!(
            plan(Some("http:web:/"), Some(("web", 8080))),
            Plan::Ask {
                url: "http://127.0.0.1:8080/".into(),
                port: "web".into()
            }
        );
    }

    #[test]
    fn the_path_the_contract_names_is_the_path_asked() {
        let Plan::Ask { url, .. } = plan(Some("http:web:/login"), Some(("web", 8080))) else {
            panic!("a declared http check on a published port is asked");
        };
        assert_eq!(url, "http://127.0.0.1:8080/login");
    }

    #[test]
    fn https_keeps_its_scheme() {
        let Plan::Ask { url, .. } = plan(Some("https:web:/"), Some(("web", 8443))) else {
            panic!("wazuh's own check");
        };
        assert!(url.starts_with("https://"), "{url}");
    }

    /// Trap 1, measured on an OPNsense still in its firmware: 443, 80 and 22
    /// all accepted on the host side. A `tcp:` check is never an answer here.
    #[test]
    fn a_tcp_check_through_the_forwarder_is_never_called_answered() {
        assert_eq!(
            plan(Some("tcp:api"), Some(("api", 55000))),
            Plan::Unprovable {
                port: "api".into(),
                why: Unprovable::TcpThroughForwarder
            }
        );
    }

    #[test]
    fn a_check_naming_a_port_this_run_did_not_publish_has_no_path() {
        // monitoring declares grafana=3000 and publishes only web.
        assert_eq!(
            plan(Some("http:grafana:/"), Some(("web", 8080))),
            Plan::Unprovable {
                port: "grafana".into(),
                why: Unprovable::NoHostPath
            }
        );
    }

    #[test]
    fn no_publish_leaves_nothing_to_ask() {
        assert_eq!(
            plan(Some("http:web:/"), None),
            Plan::Unprovable {
                port: "web".into(),
                why: Unprovable::NoHostPath
            }
        );
    }

    /// `Skipped` and `NotDeclared` both end the wait, and they are NOT the
    /// same fact: one is the person's choice over an image that declares a
    /// check, the other is an image with nothing to check. The summary prints
    /// a different sentence for each, so the plan has to keep them apart.
    #[test]
    fn skipping_the_wait_is_not_the_same_as_declaring_no_check() {
        assert_ne!(Plan::Skipped, Plan::NotDeclared);
    }

    #[test]
    fn no_ready_key_declares_nothing() {
        assert_eq!(plan(None, Some(("web", 8080))), Plan::NotDeclared);
    }

    /// Trap 2: the measured wazuh failure, replayed. An answer, then silence,
    /// then answers — only the unbroken run at the end settles it.
    #[test]
    fn an_answer_followed_by_silence_does_not_settle() {
        let mut run = 0;
        for answered in [true, false, true, true] {
            run = tally(run, answered);
            assert!(!settled(run), "settled too early at run={run}");
        }
        run = tally(run, true);
        assert!(settled(run), "three in a row settles it");
    }

    #[test]
    fn a_failure_puts_the_run_back_to_zero() {
        assert_eq!(tally(2, false), 0);
        assert_eq!(tally(0, true), 1);
    }

    #[test]
    fn three_in_a_row_and_not_two() {
        assert!(!settled(tally(tally(0, true), true)));
        assert!(settled(tally(tally(tally(0, true), true), true)));
    }

    /// ADR-0145 D2's rule, and the 302 wazuh really answers with.
    #[test]
    fn below_500_is_an_answer_and_500_up_is_not() {
        assert!(answered(200) && answered(302) && answered(401) && answered(499));
        assert!(!answered(500) && !answered(503));
    }

    #[test]
    fn the_flag_beats_the_contract_and_the_contract_beats_the_default() {
        assert_eq!(budget(Some("900s"), Some(30)), Duration::from_secs(30));
        assert_eq!(budget(Some("900s"), None), Duration::from_secs(900));
        assert_eq!(budget(None, None), DEFAULT_READY_TIMEOUT);
    }

    /// A `ready-timeout` the contract parser would have dropped cannot make
    /// the wait infinite, or zero.
    #[test]
    fn a_timeout_that_does_not_parse_falls_back_to_the_default() {
        assert_eq!(budget(Some("15m"), None), DEFAULT_READY_TIMEOUT);
        assert_eq!(budget(Some(""), None), DEFAULT_READY_TIMEOUT);
    }
}
