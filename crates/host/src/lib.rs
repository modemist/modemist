//! The app's own half of Modemist (`docs/cap-api-v1.md` §6–7): finding
//! modules on this computer and opening their AT port, the setup wizard,
//! several modules at once, and routing the page to each module's
//! capability (the one inside the module, or one run here).

pub mod client;
pub mod hostnet;
pub mod hub;
pub mod install;
pub mod remote;
pub mod router;
pub mod scan;
pub mod setup;
pub mod usb;
pub mod windev;
