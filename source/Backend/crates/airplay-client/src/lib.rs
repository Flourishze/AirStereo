pub mod connection;
pub mod dacp;
pub mod events_channel;
pub mod raop_connection;

pub use connection::{
    probe_receiver_external_active, probe_receiver_info, AirPlay2Connection, AirPlay2SetupResult,
    ConnectOutcome, PendingPinSession,
};
pub use dacp::DacpServer;
pub use events_channel::ReceiverEvent;
pub use raop_connection::{RaopConnection, RaopSetupResult};

fn check_volume_status(status: u16) -> airplay_core::Result<()> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    tracing::warn!(status, "SET_PARAMETER volume rejected");
    Err(airplay_core::AirPlayError::Rtsp { status, message: "SET_PARAMETER volume rejected".into() })
}

#[test]
fn volume_requires_success_status() {
    for status in [200, 204, 299] { assert!(check_volume_status(status).is_ok()); }
    for status in [199, 300, 403, 500] {
        assert!(matches!(check_volume_status(status), Err(airplay_core::AirPlayError::Rtsp { status: s, .. }) if s == status));
    }
}
