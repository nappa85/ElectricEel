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
    /// entities were found.
    HomeAssistantConnected {
        request_id: String,
        ok: bool,
        controls: usize,
        error: String,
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
    },
    CommandError {
        request_id: String,
        error: String,
    },
    KeyGenerated {
        ok: bool,
        pem: String,
        error: String,
    },
    Paired {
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
        cover_left_action: crate::cover_action::CoverAction,
        cover_right_action: crate::cover_action::CoverAction,
        vehicle_name: String,
        notification_enabled: bool,
        notification_actions: Vec<crate::cover_action::CoverAction>,
        /// See `Config::phone_may_sleep`.
        phone_may_sleep: bool,
        update_check: bool,
        /// How commands reach the car out of Bluetooth range.
        #[serde(flatten)]
        remote: RemoteView,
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

/// The remote setting as the UI shows it: `remote_mode` `off` or
/// `home_assistant`, and Home Assistant's address and how many controls
/// it found, kept while off (empty when never connected or forgotten).
#[derive(Clone, Serialize)]
pub(crate) struct RemoteView {
    #[serde(rename = "remote_mode")]
    pub(crate) mode: &'static str,
    #[serde(rename = "home_assistant_url")]
    pub(crate) url: String,
    #[serde(rename = "home_assistant_controls")]
    pub(crate) controls: usize,
}

impl Default for RemoteView {
    fn default() -> Self {
        Self {
            mode: "off",
            url: String::new(),
            controls: 0,
        }
    }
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
