//! System audio routing port: the operating-system actions a call needs (default device, call activity, change events).

use std::fmt;

/// The unique identifier of an audio device.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceUid(String);

impl DeviceUid {
    /// A device identifier from its text.
    pub fn new(uid: impl Into<String>) -> Self {
        Self(uid.into())
    }

    /// The identifier text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeviceUid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The bundle identifier of an application, or [`BundleId::ALL_APPS`] for all local applications.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BundleId(String);

impl BundleId {
    /// Sentinel value meaning "all local applications except Ramflux Aura itself".
    pub const ALL_APPS: &'static str = "*";

    /// A bundle identifier from its text.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Target all local applications except Ramflux Aura itself.
    pub fn all_apps() -> Self {
        Self(Self::ALL_APPS.to_owned())
    }

    /// Whether this target selects all local applications rather than one bundle.
    pub fn is_all_apps(&self) -> bool {
        self.0 == Self::ALL_APPS
    }

    /// The identifier text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BundleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A routing failure.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RoutingError {
    /// The operating system refused or could not be asked.
    #[error("routing unavailable: {reason}")]
    Unavailable {
        /// Why.
        reason: String,
    },
    /// No device has this identifier.
    #[error("no audio device `{0}`")]
    UnknownDevice(DeviceUid),
    /// An unexpected failure.
    #[error("routing internal error: {0}")]
    Internal(String),
}

/// What an application is doing with audio devices.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallActivity {
    /// The application has an input stream running.
    pub input_running: bool,
    /// The application has an output stream running.
    pub output_running: bool,
    /// Input devices the application uses.
    pub input_devices: Vec<DeviceUid>,
    /// Output devices the application uses.
    pub output_devices: Vec<DeviceUid>,
}

/// A change in the system the controller must react to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoutingChange {
    /// The default input device changed.
    DefaultInputChanged(DeviceUid),
    /// The default output device changed.
    DefaultOutputChanged(DeviceUid),
    /// A device appeared or disappeared.
    DeviceListChanged,
    /// The machine is going to sleep.
    Sleep,
    /// The machine woke up.
    Wake,
}

/// Operating-system audio routing (implemented by `rfa-audio` on macOS).
pub trait SystemAudioRouting: Send {
    /// The current default input device.
    fn default_input(&self) -> Result<DeviceUid, RoutingError>;

    /// Make `uid` the default input device.
    fn set_default_input(&self, uid: &DeviceUid) -> Result<(), RoutingError>;

    /// Whether a device with this identifier exists.
    fn device_exists(&self, uid: &DeviceUid) -> bool;

    /// What `app` is doing with audio devices.
    fn call_activity(&self, app: &BundleId) -> Result<CallActivity, RoutingError>;

    /// Changes since the last call, oldest first.
    fn poll_changes(&mut self) -> Vec<RoutingChange>;
}
