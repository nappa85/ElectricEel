//! Typed runtime messages. JSON is produced only at the Qt C-ABI boundary.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum PhoneKeyLink {
    Unpaired,
    BluetoothOff,
    Scanning,
    Connected,
    Authorized,
    Stopped,
    Error,
}

#[derive(Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Notification {
    Initialized {
        ok: bool,
    },
    /// The app must end (`runtime.rs` `Stop`): a panic, or a long-lived
    /// task that ended before its time. The UI quits, and the runtime shuts
    /// down as at any quit.
    CoreStopped {
        reason: String,
    },
    PhoneKeyState {
        active: bool,
        link: PhoneKeyLink,
        status: String,
        generation: u64,
    },
    PhoneKeyEvent {
        kind: crate::phone_key::PresenceEvent,
        /// `""` while no VIN is configured.
        #[serde(serialize_with = "crate::ids::or_empty")]
        vin: Option<crate::ids::Vin>,
        time: String,
        error: String,
        // Session identity is internal routing metadata, not a public D-Bus arg.
        #[serde(skip)]
        generation: u64,
    },
    StatusRefreshRequested,
    /// The answer to `ConnectHomeAssistant`: how many of the car's
    /// controls (Tesla Fleet) and telemetry readings were found.
    HomeAssistantConnected {
        request_id: String,
        ok: bool,
        controls: usize,
        readings: usize,
        error: String,
        /// Connected, but the token not stored yet: said, not hidden.
        warning: String,
    },
    /// The answer to `StartFleetLogin`: Tesla's login page for the web view.
    FleetLoginStarted {
        request_id: String,
        ok: bool,
        url: String,
        error: String,
    },
    /// The answer to `ForgetHomeAssistant` and `ForgetFleet`: whether the
    /// token is gone from the phone's secure storage. `service` is
    /// `home_assistant` or `fleet_api`, as `remote_mode` names them.
    Forgotten {
        service: String,
        ok: bool,
        error: String,
    },
    /// A setting applied at once (a Settings switch, the way out of
    /// Bluetooth range, a key's name) that was not saved: `setting` is its
    /// request's `op`. The configuration that follows shows what is saved.
    SettingNotSaved {
        setting: String,
        error: String,
    },
    /// The same setting saved: a failure said before is over.
    SettingSaved {
        setting: String,
    },
    /// The answer to `FinishFleetLogin` and `CheckFleet`: whether the login
    /// works and the car is on its account.
    FleetConnected {
        request_id: String,
        ok: bool,
        error: String,
        /// Logged in, but the car not checked or the login not stored yet.
        warning: String,
    },
    /// The public key a third-party app publishes (`appkey.rs`), as the
    /// hex of its point; empty when it could not be fetched.
    AppKeyFetched {
        request_id: String,
        ok: bool,
        key: String,
        error: String,
    },
    /// A release newer than this build, not skipped (`update.rs`).
    UpdateAvailable {
        version: String,
        /// Its release page.
        url: String,
    },
    /// A reading the phone key made while connected, for the dashboard: the
    /// same `stdout` as `command` run from the UI.
    VehicleStatus {
        #[serde(serialize_with = "crate::ids::or_empty")]
        vin: Option<crate::ids::Vin>,
        command: String,
        stdout: String,
    },
    AutomagicExportFinished {
        ok: bool,
        path: String,
        error: String,
    },
    CommandFinished {
        request_id: String,
        ok: bool,
        stdout: String,
        stderr: String,
        exit_code: i32,
        /// Which way it went when its turn came (`RunOutcome::via`):
        /// `home_assistant`, `fleet_api`, or "" (Bluetooth, or not run).
        via: &'static str,
    },
    CommandError {
        request_id: String,
        error: String,
    },
    KeyGenerated {
        request_id: String,
        ok: bool,
        pem: String,
        error: String,
        /// The stored key can't be used (`OperationError::KeyUnusable`):
        /// only then does the UI offer to replace it.
        unusable: bool,
    },
    Paired {
        request_id: String,
        ok: bool,
        output: String,
        error: String,
    },
    ConfigSaved {
        ok: bool,
        error: String,
    },
    ConfigLoaded {
        #[serde(serialize_with = "crate::ids::or_empty")]
        vin: Option<crate::ids::Vin>,
        model: crate::config::Model,
        key_name: crate::ids::KeyName,
        connect_timeout_sec: i32,
        command_timeout_sec: i32,
        has_key: bool,
        pem: String,
        /// The key's point, hex (130 digits, as `list-keys` shows keys):
        /// the Keys page marks this phone's by it. Empty without a key.
        point: String,
        cover_left_action: crate::cover_action::CoverAction,
        cover_right_action: crate::cover_action::CoverAction,
        vehicle_name: String,
        notification_enabled: bool,
        notification_actions: Vec<crate::cover_action::CoverAction>,
        /// See `Config::phone_may_sleep`.
        phone_may_sleep: bool,
        update_check: bool,
        /// How commands reach the car out of Bluetooth range.
        // Boxed: the largest part of the largest notification.
        #[serde(flatten)]
        remote: Box<RemoteView>,
        /// See `Config::key_names`.
        key_names: std::collections::BTreeMap<String, String>,
        /// This version's changes are not seen yet: "What's new" is due.
        changelog_pending: bool,
    },
    /// The answer to `Changelog`: versions' changes, newest first.
    Changelog {
        request_id: String,
        releases: Vec<crate::changelog::Release>,
    },
    DestinationPreviewed {
        request_id: String,
        ok: bool,
        /// `""` when `ok` is false.
        #[serde(serialize_with = "kind_or_empty")]
        kind: Option<crate::share::DestinationKind>,
        value1: String,
        value2: String,
        error: String,
    },
    ShareFinished {
        request_id: String,
        ok: bool,
        output: String,
        error: String,
    },
}

#[expect(clippy::ref_option, clippy::trivially_copy_pass_by_ref)] // serde `serialize_with` signature.
fn kind_or_empty<S: serde::Serializer>(
    kind: &Option<crate::share::DestinationKind>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match kind {
        Some(kind) => kind.serialize(serializer),
        None => serializer.serialize_str(""),
    }
}

/// The remote setting as the UI shows it: `remote_mode` `off`,
/// `home_assistant` or `fleet_api`, and each one's saved settings, kept
/// while another is chosen (empty when never connected or forgotten): Home
/// Assistant's address and how many controls and readings it found, the Fleet API's
/// client ID and region.
#[derive(Clone, Default, Serialize)]
pub(crate) struct RemoteView {
    #[serde(rename = "remote_mode")]
    pub(crate) mode: crate::config::RemoteMode,
    /// Whether that mode can take commands now: Home Assistant with the
    /// car's entities (a new VIN clears them), or a Tesla login. The
    /// dashboard waits for the car when it cannot.
    #[serde(rename = "remote_usable")]
    pub(crate) usable: bool,
    #[serde(rename = "home_assistant_url")]
    pub(crate) url: String,
    #[serde(rename = "home_assistant_controls")]
    pub(crate) controls: usize,
    /// Tesla Fleet Telemetry's entities, which only read.
    #[serde(rename = "home_assistant_readings")]
    pub(crate) readings: usize,
    pub(crate) fleet_client_id: String,
    /// `north_america` or `europe`; null when not logged in (the UI reads
    /// it as `""`).
    pub(crate) fleet_region: Option<crate::config::Region>,
    /// The redirect address of the last login, for the next.
    pub(crate) fleet_redirect_uri: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wire_tags_fields_and_private_metadata_match_qt_contract() {
        let event = Notification::PhoneKeyEvent {
            kind: crate::phone_key::PresenceEvent::AwayConfirmed,
            vin: Some(crate::ids::vin("5YJ3E1EA0PF000001")),
            time: "TIME".into(),
            error: String::new(),
            generation: 42,
        };
        assert_eq!(
            serde_json::to_value(event).unwrap(),
            json!({
                "type":"phone_key_event", "kind":"presence_away_confirmed",
                "vin":"5YJ3E1EA0PF000001", "time":"TIME", "error":""
            })
        );
        let state = Notification::PhoneKeyState {
            active: true,
            link: PhoneKeyLink::BluetoothOff,
            status: "STATUS".into(),
            generation: 42,
        };
        assert_eq!(
            serde_json::to_value(state).unwrap(),
            json!({
                "type":"phone_key_state", "active":true, "link":"bluetooth-off",
                "status":"STATUS", "generation":42
            })
        );
        assert_eq!(
            serde_json::to_value(Notification::StatusRefreshRequested).unwrap(),
            json!({"type":"status_refresh_requested"})
        );
        let status = Notification::VehicleStatus {
            vin: Some(crate::ids::vin("5YJ3E1EA0PF000001")),
            command: "body-controller-state".into(),
            stdout: "{}".into(),
        };
        assert_eq!(
            serde_json::to_value(status).unwrap(),
            json!({
                "type":"vehicle_status", "vin":"5YJ3E1EA0PF000001",
                "command":"body-controller-state", "stdout":"{}"
            })
        );
    }
}
