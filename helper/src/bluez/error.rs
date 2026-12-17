//! Transport failures, typed by what the caller does about them.
use crate::tesla_ble::{Outcome, Status};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Error {
    #[error("operation cancelled")]
    Cancelled,
    #[error("deadline exceeded")]
    TimedOut,
    /// Attempts kept failing until the deadline; the last one's error.
    #[error("{0}: deadline exceeded")]
    LastBeforeDeadline(String),
    /// The radio is off and we may not turn it on.
    #[error("bluez: power on adapter: {0}")]
    BluetoothOff(String),
    #[error("bluez: no Bluetooth adapter found")]
    NoAdapter,
    /// The car's link dropped before its GATT services were resolved.
    #[error("bluez: vehicle link dropped before services resolved")]
    LinkLost,
    /// An error reply, with what was being done.
    #[error("{}", dbus_text(.context, .name, .message))]
    Dbus {
        context: &'static str,
        name: String,
        message: String,
    },
    #[error("{0}")]
    Other(String),
}

fn dbus_text(context: &str, name: &str, message: &str) -> String {
    let separator = if context.is_empty() { "" } else { ": " };
    if message.is_empty() {
        // BlueZ often replies with a name only.
        format!("{context}{separator}{name}")
    } else {
        format!("{context}{separator}{name}: {message}")
    }
}

impl Error {
    pub(crate) fn is(&self, dbus_name: &str) -> bool {
        matches!(self, Self::Dbus { name, .. } if name == dbus_name)
    }

    /// Says what was being done when an error reply came.
    pub(crate) fn during(self, context: &'static str) -> Self {
        match self {
            Self::Dbus { name, message, .. } => Self::Dbus {
                context,
                name,
                message,
            },
            other => other,
        }
    }

    pub(crate) fn is_bluetooth_off(&self) -> bool {
        matches!(self, Self::BluetoothOff(_)) || self.is("org.bluez.Error.NotPowered")
    }

    /// A lasting adapter or radio failure (no controller, radio off,
    /// bluetoothd gone): retrying will not fix it.
    pub(crate) fn is_adapter_failure(&self) -> bool {
        matches!(self, Self::NoAdapter)
            || self.is_bluetooth_off()
            || self.is("org.bluez.Error.NotReady")
            || self.is("org.freedesktop.DBus.Error.ServiceUnknown")
    }

    pub(crate) fn status(&self) -> Status {
        match self {
            Self::Cancelled => Status::Cancelled,
            Self::TimedOut | Self::LastBeforeDeadline(_) => Status::TimedOut,
            Self::LinkLost => Status::NotConnected,
            _ if self.is("org.bluez.Error.NotConnected")
                || self.is("org.freedesktop.DBus.Error.UnknownObject") =>
            {
                Status::NotConnected
            }
            _ if self.is_bluetooth_off() => Status::BluetoothOff,
            _ => Status::Failed,
        }
    }

    pub(crate) fn outcome(&self) -> Outcome {
        Outcome {
            status: self.status(),
            payload: Vec::new(),
            error: self.to_string(),
        }
    }
}

impl From<zbus::Error> for Error {
    fn from(error: zbus::Error) -> Self {
        use zbus::DBusError;
        let (name, message) = match &error {
            zbus::Error::MethodError(name, message, _) => {
                (name.to_string(), message.clone().unwrap_or_default())
            }
            // zbus gives the standard errors types of their own.
            zbus::Error::FDO(standard) => match &**standard {
                zbus::fdo::Error::ZBus(inner) => return Self::Other(inner.to_string()),
                standard => (
                    standard.name().to_string(),
                    standard.description().unwrap_or_default().to_string(),
                ),
            },
            _ => return Self::Other(error.to_string()),
        };
        Self::Dbus {
            context: "",
            name,
            message,
        }
    }
}
