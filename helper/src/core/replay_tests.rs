//! Replays the Quint model's traces against `Core`, so the model
//! (`model/phone_key_lifecycle.qnt`) and the code cannot drift apart
//! unnoticed (see docs/verification.md).
//!
//! `model/traces/*.itf.json` are runs of the model's `replayStep`, written
//! by `quint run --mbt`: every state names the action that led to it and
//! the model's random choices. Each action is done for real, on a `Core`
//! over the fake Go library scripted with those choices (a start or a stop
//! that fails, a pairing the car refuses), and then every part of the state
//! the code has is compared with the model's.
use super::{Core, Pairing};
use crate::config::{Config, VinState};
use crate::ids::Vin;
use crate::protocol_client::ProtocolClient;
use crate::rt;
use crate::tesla_ble::fake;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// The model's VINs "A" and "B"; used by no other test.
const VIN_A: &str = "5YJ3E1EA0PF900001";
const VIN_B: &str = "5YJ3E1EA0PF900002";

fn real_vin(model: &str) -> Option<&'static str> {
    match model {
        "A" => Some(VIN_A),
        "B" => Some(VIN_B),
        _ => None,
    }
}

fn model_vin(vin: Option<Vin>) -> &'static str {
    match vin.map(|vin| vin.to_string()).as_deref() {
        Some(VIN_A) => "A",
        Some(VIN_B) => "B",
        Some(_) => "other",
        None => "none",
    }
}

fn int(value: &Value) -> u64 {
    value["#bigint"]
        .as_str()
        .and_then(|text| text.parse().ok())
        .unwrap_or_else(|| panic!("not an ITF integer: {value}"))
}

/// A nondeterministic choice the model made in this step, true when the
/// step made none.
fn choice(state: &Value, name: &str) -> bool {
    let pick = &state["mbt::nondetPicks"][name];
    pick["tag"] != "Some" || pick["value"].as_bool().unwrap_or(true)
}

/// Fake library behaviour for the next step, for both VINs.
fn script(start_ok: bool, stop_ok: bool, approved: bool) {
    let mut statuses = HashMap::new();
    let failed = || (fake::FAILED, "scripted by the model replay".to_string());
    if !start_ok {
        statuses.insert(fake::WATCH_START, failed());
    }
    if !stop_ok {
        statuses.insert(fake::WATCH_STOP, failed());
    }
    if !approved {
        statuses.insert(fake::VEHICLE_COMMAND, failed());
    }
    for vin in [VIN_A, VIN_B] {
        fake::script(
            vin,
            fake::Script {
                statuses: statuses.clone(),
                ..fake::Script::default()
            },
        );
    }
}

/// The runtime's side of the lifecycle, and what the replay remembers.
struct Replay {
    _dir: tempfile::TempDir,
    core: Core,
    /// The runtime's `stopped` counter.
    stopped: u64,
    resume: bool,
    connect_timeout: i32,
    pairing: Option<Pairing>,
    /// Public point of each model key id seen so far.
    keys: HashMap<u64, Vec<u8>>,
}

impl Replay {
    fn new(initial: &Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let vin = real_vin(initial["cfgVin"].as_str().unwrap());
        Config {
            vin: vin.map(crate::ids::vin),
            vin_state: if initial["cfgPaired"].as_bool().unwrap() {
                VinState::Paired
            } else {
                VinState::Unpaired
            },
            ..Config::default()
        }
        .save(&dir.path().join("config.json"))
        .unwrap();
        let model_key = int(&initial["cfgKey"]);
        let mut keys = HashMap::new();
        if model_key != 0 {
            let key = crate::keys::write_legacy_files(
                &dir.path().join("private_key.pem"),
                &dir.path().join("public_key.pem"),
            );
            keys.insert(model_key, key.public_point());
        }
        let core = Core::new(
            dir.path(),
            Some(ProtocolClient::with_library(fake::library())),
        )
        .unwrap();
        Self {
            _dir: dir,
            core,
            stopped: 0,
            resume: false,
            connect_timeout: 20,
            pairing: None,
            keys,
        }
    }

    fn client(&self) -> &ProtocolClient {
        self.core.protocol()
    }

    fn set_config(&self, vin: Option<&str>) {
        rt::block_on(
            self.core
                .set_config(vin.unwrap_or(""), "", "phone", self.connect_timeout, 5),
        )
        .unwrap();
    }

    /// Does `action` for real; `before` and `state` are the model's states
    /// around it.
    fn apply(&mut self, action: &str, before: &Value, state: &Value) {
        let ok = choice(state, "ok");
        let radio_ok = choice(state, "radioOk");
        script(ok, radio_ok, choice(state, "approved"));
        let core = &self.core;
        match action {
            // `run_ble` starts presence unless shutdown began first.
            "boot" if before["st"]["shutdown"].as_bool().unwrap() => (),
            "boot" | "restart" => {
                let _ = rt::block_on(core.start_phone_key());
            }
            "top" if self.resume => {
                self.resume = false;
                rt::block_on(core.handle_resume());
            }
            "top" => {
                let due = choice(state, "due");
                if core.phone_key_retry_at.lock().unwrap().is_some() {
                    *core.phone_key_retry_at.lock().unwrap() = Some(if due {
                        Instant::now()
                    } else {
                        Instant::now() + Duration::from_secs(3600)
                    });
                }
                rt::block_on(core.retire_for_maintenance(
                    std::mem::take(&mut self.stopped),
                    std::time::Instant::now(),
                ));
            }
            "idle" => (),
            "setVin" => {
                let vin = &state["mbt::nondetPicks"]["vin"]["value"];
                self.set_config(real_vin(vin.as_str().unwrap()));
            }
            "setTimeouts" => {
                self.connect_timeout = if self.connect_timeout == 20 { 21 } else { 20 };
                self.set_config(real_vin(before["st"]["cfgVin"].as_str().unwrap()));
                // The runtime's start after the save (`FollowUp::RestartPhoneKey`).
                let _ = rt::block_on(self.core.start_phone_key());
            }
            "generateKey" => {
                rt::block_on(core.generate_key(true)).unwrap();
                let key = core.private_key(false).unwrap();
                self.keys
                    .insert(int(&state["st"]["cfgKey"]), key.public_point());
            }
            "pairBegin" => {
                self.pairing = rt::block_on(core.prepare_pairing())
                    .ok()
                    .and_then(Result::ok);
            }
            "pairEnd" => {
                let pairing = self.pairing.take().expect("pairing prepared");
                if rt::block_on(core.enroll(&pairing)).is_ok_and(|outcome| outcome.ok) {
                    rt::block_on(core.finish_pairing(&pairing)).unwrap();
                    let _ = rt::block_on(core.start_phone_key());
                }
            }
            "runCommand" => {
                let _ = rt::block_on(core.run("honk", &[]));
            }
            "finish" => {
                rt::block_on(core.stop_phone_key());
                rt::block_on(core.reap_session());
            }
            "sessionFailsNoticed" => {
                let vin = before["st"]["slot"]["vin"].as_str().unwrap();
                fake::stop_sessions(real_vin(vin).unwrap());
            }
            "watchFails" => {
                let vin = before["st"]["slot"]["vin"].as_str().unwrap();
                fake::observe(
                    real_vin(vin).unwrap(),
                    fake::ObservationKind::WatchFailed,
                    fake::FAILED,
                );
            }
            "drainEvent" => {
                while let Some(event) = core.drain_phone_key_event() {
                    if event.kind == crate::phone_key::PresenceEvent::Stopped
                        && crate::lifecycle::is_current(event.generation, core.session_generation())
                    {
                        self.stopped = self.stopped.max(event.generation);
                    }
                }
            }
            "appResumed" => self.resume = true,
            "guiShutdownQuiesced" => core.cancel_session(),
            other => panic!("the replay does not know the model action {other}"),
        }
    }

    /// What the code has of the model's state, as (name, model, real).
    fn differences(&self, state: &Value) -> Vec<(&'static str, String, String)> {
        let st = &state["st"];
        let core = &self.core;
        let client = self.client();
        let model_bool = |name: &str| st[name].as_bool().unwrap().to_string();
        let model_int = |name: &str| int(&st[name]).to_string();
        let slot = if int(&st["slot"]["id"]) == 0 {
            "none".to_string()
        } else {
            format!("alive={}", st["slot"]["alive"].as_bool().unwrap())
        };
        let model_key = int(&st["cfgKey"]);
        let real_key = core.private_key(false).ok().map(|key| key.public_point());
        let key_matches = match (model_key, &real_key) {
            (0, None) => true,
            (id, Some(point)) => self.keys.get(&id).is_none_or(|known| known == point),
            _ => false,
        };
        let cfg = core.cfg.lock().unwrap().clone();
        let mut fields = vec![
            (
                "cfgVin",
                st["cfgVin"].as_str().unwrap().to_string(),
                model_vin(cfg.vin).to_string(),
            ),
            (
                "cfgPaired",
                model_bool("cfgPaired"),
                (cfg.vin_state == VinState::Paired).to_string(),
            ),
            (
                "cfgKey",
                format!("key {model_key}"),
                if key_matches {
                    format!("key {model_key}")
                } else {
                    "another key".into()
                },
            ),
            (
                "enabled",
                model_bool("enabled"),
                core.phone_key_enabled().to_string(),
            ),
            (
                "started",
                model_bool("started"),
                core.phone_key_started.load(Ordering::SeqCst).to_string(),
            ),
            (
                "retryPending",
                model_bool("retryPending"),
                core.phone_key_retry_at
                    .lock()
                    .unwrap()
                    .is_some()
                    .to_string(),
            ),
            (
                "gen",
                model_int("gen"),
                core.session_generation().to_string(),
            ),
            (
                "mode",
                model_bool("mode"),
                client.mode_for_test().to_string(),
            ),
            (
                "slot",
                slot,
                client
                    .slot_for_test()
                    .map_or("none".into(), |alive| format!("alive={alive}")),
            ),
            (
                "ctrlRunning",
                model_bool("ctrlRunning"),
                client.controller_running_for_test().to_string(),
            ),
            (
                "stoppedCounter",
                model_int("stoppedCounter"),
                self.stopped.to_string(),
            ),
        ];
        // After cancellation the real controller may or may not have
        // reported a stop before quitting; nothing reads it any more.
        if !st["shutdown"].as_bool().unwrap() {
            fields.push((
                "terminal",
                model_int("terminal"),
                client.terminal_for_test().to_string(),
            ));
        }
        fields.retain(|(_, model, real)| model != real);
        fields
    }
}

fn replay(path: &Path) {
    let trace: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let name = path.file_name().unwrap().to_string_lossy();
    let states = trace["states"].as_array().unwrap();
    let mut replay = Replay::new(&states[0]["st"]);
    let mut done = vec![];
    for (step, pair) in states.windows(2).enumerate() {
        let (before, state) = (&pair[0], &pair[1]);
        let action = state["mbt::actionTaken"].as_str().unwrap();
        replay.apply(action, before, state);
        done.push(action);
        // The controller runs as its own task: give it time to settle.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut differences = replay.differences(state);
        while !differences.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            differences = replay.differences(state);
        }
        assert!(
            differences.is_empty(),
            "{name}: after step {} ({action}) the code differs from the model: {differences:?}\nsteps: {done:?}",
            step + 1,
        );
    }
    rt::block_on(replay.core.stop_phone_key());
}

#[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
#[test]
fn code_follows_the_lifecycle_model() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("model/traces");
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
