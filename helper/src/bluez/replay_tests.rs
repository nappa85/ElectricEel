//! Replays the radio model's traces against the code, so the model
//! (`model/radio.qnt`) and the code cannot drift apart unnoticed (see
//! docs/verification.md).
//!
//! `model/radio-traces/*.itf.json` are runs of the model's `replayStep`,
//! written by `quint run --mbt`. Each trace runs the phone key for real:
//! `ProtocolClient`'s presence controller over this radio, the fake
//! bluetoothd (with `ConnectDevice`) and the fake Go library, on a frozen
//! clock. The replay does each event and deadline of the trace (the car
//! comes and goes, a link drops, a pending request fails, the retry wait is
//! over); the code then reacts by itself, and once the model's reactions are
//! done too, every part of the state the code has is compared with the
//! model's. The model's choices (a handshake or a status poll that fails, Go
//! closing the link) script the fake Go library before the event that leads
//! to them.
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::fake::{Answer, FakeBluez, ADDRESS, VIN as CAR_VIN};
use super::radio::Radio;
use super::watcher::Pacing;
use crate::ble::{MakeRadio, Session};
use crate::clock::Clock;
use crate::ids::Vin;
use crate::keys::PrivateKey;
use crate::protocol_client::{Deadline, ProtocolClient};
use crate::rt;
use crate::tesla_ble::fake::{self as library, Planned};

/// The fake library's session; used by no other test.
const VIN: &str = "5YJ3E1EA0PF499970";
/// Seconds. Bounds the watcher's start too, which takes longer while the
/// whole suite runs; a connection to a car out of range is retried until it
/// ends.
const CONNECT_TIMEOUT: i32 = 3;
const COMMAND_TIMEOUT: i32 = 2;
/// The model's `MaxFast`.
const MAX_FAST: u32 = 2;
/// Any error but the few the watcher handles apart.
const ATTEMPT_FAILED: &str = "org.bluez.Error.Failed";

/// The model's reactions: the code does these by itself.
const REACTIONS: [&str; 8] = [
    "watcherResumes",
    "linkSeesDrop",
    "linkSeesClose",
    "presenceTick",
    "connectStarts",
    "linkOpens",
    "handshakeEnds",
    "statusPolls",
];

fn text<'a>(state: &'a Value, field: &str) -> &'a str {
    state[field]
        .as_str()
        .unwrap_or_else(|| panic!("{field} is not a string: {state}"))
}

fn flag(state: &Value, field: &str) -> bool {
    state[field]
        .as_bool()
        .unwrap_or_else(|| panic!("{field} is not a boolean: {state}"))
}

fn int(state: &Value, field: &str) -> u64 {
    state[field]["#bigint"]
        .as_str()
        .and_then(|text| text.parse().ok())
        .unwrap_or_else(|| panic!("{field} is not an ITF integer: {state}"))
}

/// A choice the model made in this step.
fn pick<'a>(step: &'a Value, name: &str) -> &'a Value {
    let pick = &step["mbt::nondetPicks"][name];
    assert_eq!(pick["tag"], "Some", "no choice {name}: {step}");
    &pick["value"]
}

fn action(step: &Value) -> &str {
    step["mbt::actionTaken"].as_str().unwrap()
}

/// The outcome of the Go operation a reaction ends, from the model's choices
/// and the state before it.
fn planned(step: &Value, before: &Value) -> Option<(u32, Planned)> {
    // `goCloses`: only a link that is up and not closed yet.
    let closable = text(before, "link") == "up" && text(before, "goClose") == "none";
    let ok = || Planned {
        status: 0,
        error: String::new(),
        close: None,
    };
    match action(step) {
        "handshakeEnds" => {
            let usable = closable && flag(before, "acl");
            if pick(step, "ok").as_bool().unwrap() && usable {
                return Some((library::CONNECT, ok()));
            }
            let dropped = pick(step, "dropped").as_bool().unwrap();
            let unusable = pick(step, "reason").as_str().unwrap() == "unusable";
            Some((
                library::CONNECT,
                Planned {
                    status: if dropped {
                        library::NOT_CONNECTED
                    } else {
                        library::FAILED
                    },
                    error: "handshake failed (model replay)".into(),
                    close: closable.then_some(unusable),
                },
            ))
        }
        "statusPolls" => Some((
            library::BODY_CONTROLLER_STATE,
            match pick(step, "outcome").as_str().unwrap() {
                "ok" => ok(),
                "closed" => Planned {
                    status: library::UNCERTAIN,
                    error: "link given up (model replay)".into(),
                    close: closable.then_some(true),
                },
                _ => Planned {
                    status: library::TIMED_OUT,
                    error: "no answer (model replay)".into(),
                    close: None,
                },
            },
        )),
        _ => None,
    }
}

/// Scripts the fake library with the outcomes of the reactions to come.
fn script(reactions: &[Value]) {
    let mut planned_by_code: HashMap<u32, VecDeque<Planned>> = HashMap::new();
    for pair in reactions.windows(2) {
        if let Some((code, outcome)) = planned(&pair[1], &pair[0]["st"]) {
            planned_by_code.entry(code).or_default().push_back(outcome);
        }
    }
    library::script(
        VIN,
        library::Script {
            planned: planned_by_code,
            ..library::Script::default()
        },
    );
}

struct Replay {
    fake: FakeBluez,
    client: ProtocolClient,
}

impl Replay {
    fn new() -> Self {
        let fake = FakeBluez::start();
        // bluetoothd -E: the car is waited for by address.
        fake.state().experimental = true;
        let clock = Clock::frozen();
        let pacing = Pacing {
            max_fast_address: MAX_FAST,
            ..Pacing::default()
        };
        let address = fake.address.clone();
        let make: MakeRadio = Arc::new(move |protocol, _vin, saved| {
            // The fake car advertises the beacon of its own VIN.
            Radio::at(
                protocol,
                CAR_VIN,
                saved,
                Some(address.clone()),
                pacing,
                clock,
            )
        });
        let client = ProtocolClient::with_radio(library::library(), clock, make);
        let vin: Vin = VIN.parse().unwrap();
        client.set_vehicle_address(Some(vin), Some(ADDRESS.parse().unwrap()));
        library::script(VIN, library::Script::default());
        rt::block_on(client.start_presence(
            vin,
            &PrivateKey::generate(),
            crate::protocol_client::Timeouts {
                connect: CONNECT_TIMEOUT,
                command: COMMAND_TIMEOUT,
            },
        ))
        .unwrap();
        Self { fake, client }
    }

    fn session(&self) -> Arc<Session> {
        self.client.session_for_test().expect("a session")
    }

    fn radio<T>(&self, use_radio: impl FnOnce(&Radio) -> T) -> T {
        let session = self.session();
        use_radio(session.bluez().expect("the radio over the fake bluetoothd"))
    }

    /// Does an event or a deadline of the model.
    fn apply(&self, action: &str) {
        match action {
            // A car in range answers `Device1.Connect`; `ConnectDevice`
            // waits until `aclUp`.
            "carComes" => self.fake.state().connect = Answer::Connected,
            "carGoes" => self.fake.state().connect = Answer::Error(ATTEMPT_FAILED),
            "aclUp" => self.fake.car_arrives(),
            "aclDrop" => self.fake.car_leaves(),
            "callFailsFast" => self.fake.latest_attempt_ends(ATTEMPT_FAILED),
            "callTimesOut" => {
                // The attempt lasted as long as the kernel's limit.
                assert!(self.radio(Radio::expire_watcher), "no watcher");
                self.fake.latest_attempt_ends(ATTEMPT_FAILED);
            }
            "advertisement" => self.fake.advertises(-50),
            // The code cannot sleep: the state compared after it says
            // whether it would let the phone.
            "suspend" => {}
            "watcherRetries" | "watcherRefreshes" => {
                assert!(self.radio(Radio::expire_watcher), "no watcher");
            }
            "targetExpires" => self.client.expire_for_test(Deadline::Target),
            "retryElapses" => self.client.expire_for_test(Deadline::Retry),
            "capElapses" => self.client.expire_for_test(Deadline::KeepAwake),
            "pollElapses" => self.client.expire_for_test(Deadline::StatusPoll),
            "departs" => self.client.expire_for_test(Deadline::Departure),
            other => panic!("the replay does not know the model action {other}"),
        }
    }

    /// Where the code differs from the model state `model`: (field, model,
    /// code).
    fn differences(&self, model: &Value) -> Vec<(&'static str, String, String)> {
        let session = self.session();
        let Some(radio) = session.bluez() else {
            return vec![("radio", "the fake bluetoothd".into(), "none".into())];
        };
        let Some(watcher) = radio.watcher_probe() else {
            return vec![("watcher", "running".into(), "none".into())];
        };
        let link = radio.link_probe();
        let presence = self.client.presence_probe();
        let (acl, discovering, waiting) = {
            let state = self.fake.state();
            (state.connected, state.discovering, state.waiting.len())
        };
        let calling = usize::from(watcher.pending == "calling");
        let paused = flag(model, "paused");
        let passive_failed = flag(model, "passiveFailed");
        let mut fields: Vec<(&'static str, String, String)> = vec![
            ("acl", flag(model, "acl").to_string(), acl.to_string()),
            (
                "discovering",
                (passive_failed && !paused).to_string(),
                discovering.to_string(),
            ),
            ("paused", paused.to_string(), watcher.paused.to_string()),
            (
                "pending",
                text(model, "pending").into(),
                watcher.pending.into(),
            ),
            // The call the watcher waits on has reached bluetoothd: until
            // the watcher takes in the end of a call, it still says calling,
            // and the next event would miss the call it meant.
            (
                "call at bluetoothd",
                (text(model, "pending") == "calling").to_string(),
                (calling == 1 && waiting >= 1).to_string(),
            ),
            (
                "fast",
                int(model, "fast").to_string(),
                watcher.fast.to_string(),
            ),
            (
                "passiveFailed",
                passive_failed.to_string(),
                watcher.passive_failed.to_string(),
            ),
            (
                "leftToBluez",
                flag(model, "leftToBluez").to_string(),
                (waiting > calling).to_string(),
            ),
            ("link", text(model, "link").into(), link.link.into()),
            (
                "goClose",
                (text(model, "goClose") != "none").to_string(),
                link.closed.to_string(),
            ),
            (
                "lossReports",
                int(model, "lossReports").to_string(),
                session.link_losses().to_string(),
            ),
            (
                "keyConnected",
                flag(model, "keyConnected").to_string(),
                presence.connected.to_string(),
            ),
            (
                "near",
                flag(model, "near").to_string(),
                presence.near.to_string(),
            ),
            (
                "targetFresh",
                flag(model, "targetFresh").to_string(),
                presence.fresh_target.to_string(),
            ),
            (
                "retryDue",
                flag(model, "retryDue").to_string(),
                presence.retry_due.to_string(),
            ),
            (
                "episode",
                text(model, "episode").into(),
                presence.episode.into(),
            ),
            // core.rs `cpu_lease_wanted` with "Let the phone sleep" on.
            (
                "leaseWanted",
                (text(model, "episode") == "on").to_string(),
                (!presence.connects_by_address || presence.retry_awake).to_string(),
            ),
            (
                "outcomes left",
                "0".into(),
                library::unplanned(VIN).to_string(),
            ),
        ];
        fields.retain(|(_, model, code)| model != code);
        fields
    }

    /// Waits for the code to settle where the model did. The code reacts on
    /// its own tasks: it must reach the model's state and stay there.
    fn settle(&self, model: &Value) -> Vec<(&'static str, String, String)> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let differences = self.differences(model);
            if differences.is_empty() {
                thread::sleep(Duration::from_millis(20));
                let differences = self.differences(model);
                if differences.is_empty() {
                    return differences;
                }
            }
            if Instant::now() >= deadline {
                return differences;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn replay(path: &Path) {
    let trace: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let name = path.file_name().unwrap().to_string_lossy();
    let states = trace["states"].as_array().unwrap();
    let replay = Replay::new();
    let differences = replay.settle(&states[0]["st"]);
    assert!(
        differences.is_empty(),
        "{name}: the code starts unlike the model: {differences:?}"
    );
    let mut done = vec![];
    let mut at = 1;
    while at < states.len() {
        let event = action(&states[at]);
        assert!(
            !REACTIONS.contains(&event),
            "{name}: {event} is not an event"
        );
        let mut end = at + 1;
        while end < states.len() && REACTIONS.contains(&action(&states[end])) {
            end += 1;
        }
        script(&states[at..end]);
        replay.apply(event);
        done.push(event);
        let differences = replay.settle(&states[end - 1]["st"]);
        assert!(
            differences.is_empty(),
            "{name}: after step {at} ({event}, then {:?}) the code differs from the model \
             (field, model, code): {differences:?}\nevents: {done:?}",
            states[at + 1..end].iter().map(action).collect::<Vec<_>>(),
        );
        at = end;
    }
}

#[cfg_attr(miri, ignore = "D-Bus and threads are outside Miri")]
#[test]
fn code_follows_the_radio_model() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("model/radio-traces");
    let mut traces: Vec<_> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    traces.sort();
    assert!(!traces.is_empty(), "no traces in {}", directory.display());
    for trace in &traces {
        replay(trace);
    }
}
