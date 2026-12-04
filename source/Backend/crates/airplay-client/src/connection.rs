use crate::events_channel::{parse_event_remote_command, parse_event_volume, ReceiverEvent};
use airplay_audio::{alac_magic_cookie, RtpCipherMode, RtpTarget};
use airplay_core::{AirPlayError, AudioCodec, AudioFormat, DeviceDescriptor, Result};
use airplay_crypto::chacha::HapStreamCipher;
use airplay_crypto::hkdf_sha512_32;
use airplay_pairing::pair_setup::PairSetupClient;
use airplay_pairing::pair_verify::PairVerifyClient;
use airplay_pairing::store::{PairingRecord, PairingStore};
use airplay_pairing::HapSessionKeys;
use airplay_rtsp::{RtspConnection, RtspRequest, RtspSession};
use plist::{Dictionary, Value};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::time::{Duration, Instant};

/// Lightweight plaintext `GET /info` probe returning `(model, external_active)` without interrupting playback.
pub async fn probe_receiver_info(ip: IpAddr, port: u16) -> Result<(String, bool)> {
    let mut conn = RtspConnection::connect(SocketAddr::new(ip, port), Duration::from_millis(1500)).await?;
    let req = RtspRequest::new("GET", "/info")
        .header("CSeq", "1")
        .header("User-Agent", "AirPlay/700.1");
    let resp = conn.send_request(&req, Duration::from_millis(1500)).await?;
    if resp.status_code != 200 {
        return Err(AirPlayError::Rtsp {
            status: resp.status_code,
            message: format!("GET /info probe returned {}", resp.status_code),
        });
    }
    let plist_val = resp.body_as_plist()?;
    let dict = plist_val.as_dictionary();
    let model = dict
        .and_then(|d| d.get("model"))
        .and_then(|v| v.as_string())
        .unwrap_or("")
        .to_string();
    let status_flags = dict
        .and_then(|d| d.get("statusFlags"))
        .and_then(|v| v.as_unsigned_integer())
        .unwrap_or(0);
    // HomePod OS 27 flips bit 22 (0x400000) when an external AirPlay / SharedGroup session is active.
    let external_active = (status_flags & 0x400000) != 0;
    tracing::debug!(
        "GET /info probe {ip}:{port}: model={model} statusFlags=0x{status_flags:X} external_active={external_active}"
    );
    Ok((model, external_active))
}

/// Lightweight plaintext `GET /info` probe to check whether an AirPlay 2 receiver (e.g. HomePod)
/// is currently playing an external session (`statusFlags & 0x400000`, bit 22).
pub async fn probe_receiver_external_active(ip: IpAddr, port: u16) -> Result<bool> {
    probe_receiver_info(ip, port).await.map(|(_, active)| active)
}

#[derive(Debug, Clone)]
pub struct AirPlay2SetupResult {
    pub rtp_target: RtpTarget,
    pub latency_min_samples: u32,
    pub event_port: u16,
}

/// Full AirPlay 2 RTSP/HAP/PTP client matching Apple HomePod (`AudioAccessory*`, os 27+)
/// and AirPlay 2 receiver handshake, supporting both 44.1 kHz and 48 kHz.
pub struct AirPlay2Connection {
    pub device: DeviceDescriptor,
    pub ip: IpAddr,
    session: RtspSession,
    keys: HapSessionKeys,
    pub shared_audio_key: [u8; 32],
    pub ssrc: u32,
    pub session_uuid: String,
    event_stop_tx: Option<tokio::sync::watch::Sender<bool>>,
}

/// Result of initiating an AirPlay 2 RTSP/HAP handshake.
pub enum ConnectOutcome {
    Connected(AirPlay2Connection),
    NeedPassword { rejected: bool },
    NeedPin(PendingPinSession),
}

/// Holds a live RTSP TCP session that has already called `POST /pair-pin-start` on an Apple TV
/// (or other PIN-protected AirPlay 2 receiver), keeping the on-screen 4-digit PIN valid while
/// waiting for the user to enter it on Windows.
pub struct PendingPinSession {
    pub device: DeviceDescriptor,
    pub ip: IpAddr,
    pub device_key: String,
    ssrc: u32,
    session: RtspSession,
}

impl PendingPinSession {
    /// Complete interactive HAP Pair-Setup (M1..M6) on the live session, persist long-term
    /// Ed25519 credentials into `pairings.json`, then run `POST /pair-verify` (M1..M4) to
    /// establish encrypted RTSP control framing.
    pub async fn complete_with_pin(
        mut self,
        pin: &str,
        data_dir: Option<&Path>,
    ) -> Result<AirPlay2Connection> {
        let pin_trimmed = pin.trim();
        let client_id_str = random_uuid_upper();
        let client_id = client_id_str.as_bytes().to_vec();
        let mut ps = PairSetupClient::new_with_pin(pin_trimmed, false, client_id.clone())?;

        // M1 -> M2 (non-transient, X-Apple-HKP: 3)
        let m1 = ps.build_m1();
        let m2_resp = self.session.post_tlv_hkp("/pair-setup", 3, m1).await?;
        tracing::info!(
            "AirPlay2 PIN Pair-Setup M1/M2 {} -> HTTP {} ({} bytes)",
            self.ip,
            m2_resp.status_code,
            m2_resp.body.len()
        );
        if m2_resp.status_code == 401 || m2_resp.status_code == 403 || m2_resp.status_code == 470 {
            return Err(AirPlayError::PinRejected(format!(
                "Pair-Setup M1 rejected (HTTP {})",
                m2_resp.status_code
            )));
        }
        if m2_resp.status_code != 200 {
            return Err(AirPlayError::Rtsp {
                status: m2_resp.status_code,
                message: format!("PIN Pair-Setup M1 failed: {}", m2_resp.reason),
            });
        }
        if let Some(code) = PairSetupClient::tlv_error_code(&m2_resp.body) {
            if code == 0x03 {
                return Err(AirPlayError::AuthBackoff(
                    "Receiver temporarily rate-limited PIN attempts (0x03). Wait a few seconds and retry.".into(),
                ));
            }
            return Err(AirPlayError::PinRejected(format!(
                "PIN Pair-Setup M2 error 0x{code:02X}"
            )));
        }

        // M3 -> M4 (SRP proof using on-screen PIN)
        let m3 = ps.process_m2_build_m3(&m2_resp.body)?;
        let m4_resp = self.session.post_tlv_hkp("/pair-setup", 3, m3).await?;
        tracing::info!(
            "AirPlay2 PIN Pair-Setup M3/M4 {} -> HTTP {} ({} bytes)",
            self.ip,
            m4_resp.status_code,
            m4_resp.body.len()
        );
        if m4_resp.status_code == 401 || m4_resp.status_code == 403 || m4_resp.status_code == 470 {
            return Err(AirPlayError::PinRejected(format!(
                "PIN Pair-Setup M3 rejected (HTTP {})",
                m4_resp.status_code
            )));
        }
        if m4_resp.status_code != 200 {
            return Err(AirPlayError::Rtsp {
                status: m4_resp.status_code,
                message: format!("PIN Pair-Setup M3 failed: {}", m4_resp.reason),
            });
        }
        if let Some(code) = PairSetupClient::tlv_error_code(&m4_resp.body) {
            if code == 0x03 {
                return Err(AirPlayError::AuthBackoff(
                    "Receiver temporarily rate-limited PIN attempts (0x03). Wait a few seconds and retry.".into(),
                ));
            }
            return Err(AirPlayError::PinRejected(format!(
                "Incorrect PIN or authentication rejected (M4 error 0x{code:02X})"
            )));
        }

        // M5 -> M6 (Ed25519 long-term identity exchange)
        let m5 = ps.build_m5(&m4_resp.body)?;
        let m6_resp = self.session.post_tlv_hkp("/pair-setup", 3, m5).await?;
        tracing::info!(
            "AirPlay2 PIN Pair-Setup M5/M6 {} -> HTTP {} ({} bytes)",
            self.ip,
            m6_resp.status_code,
            m6_resp.body.len()
        );
        if m6_resp.status_code != 200 {
            return Err(AirPlayError::PinRejected(format!(
                "PIN Pair-Setup M5 rejected (HTTP {})",
                m6_resp.status_code
            )));
        }
        if let Some(code) = PairSetupClient::tlv_error_code(&m6_resp.body) {
            return Err(AirPlayError::PinRejected(format!(
                "PIN Pair-Setup M6 error 0x{code:02X}"
            )));
        }
        let (accessory_ltpk, _setup_keys) = ps.process_m6(&m6_resp.body)?;
        let signing_seed = ps.client_signing_seed();

        if let Some(dir) = data_dir {
            let store = PairingStore::new(dir);
            let record = PairingRecord::new(&client_id, signing_seed, &accessory_ltpk);
            if let Err(e) = store.save(&self.device_key, record) {
                tracing::warn!("Failed to persist pairing for {}: {e}", self.device_key);
            } else {
                tracing::info!(
                    "Saved HAP pairing credential for {} ({}) to {}",
                    self.ip,
                    self.device_key,
                    store.path().display()
                );
            }
        }

        // Run Pair-Verify (M1..M4) to establish HAP control encryption keys (required on tvOS / Apple TV).
        // Some receivers close the socket right after M6; reconnect cleanly once if the first attempt hits I/O EOF.
        let verify_keys = match run_pair_verify(&mut self.session, &client_id, signing_seed).await {
            Ok(keys) => keys,
            Err(AirPlayError::Io(_)) | Err(AirPlayError::Disconnected(_)) => {
                tracing::info!(
                    "Receiver {} closed socket after Pair-Setup M6; reconnecting for Pair-Verify",
                    self.ip
                );
                let port = self.device.airplay_port;
                self.session = RtspSession::connect(SocketAddr::new(self.ip, port), self.ssrc).await?;
                run_pair_verify(&mut self.session, &client_id, signing_seed).await?
            }
            Err(e) => return Err(e),
        };

        AirPlay2Connection::finalize_encrypted(
            self.device,
            self.ip,
            self.session,
            verify_keys,
            self.ssrc,
        )
    }
}

async fn run_pair_verify(
    session: &mut RtspSession,
    client_id: &[u8],
    signing_seed: [u8; 32],
) -> Result<HapSessionKeys> {
    let mut pv = PairVerifyClient::new(client_id.to_vec(), signing_seed);
    let m1 = pv.build_m1();
    let m2_resp = session.post_tlv_hkp("/pair-verify", 3, m1).await?;
    if m2_resp.status_code == 401 || m2_resp.status_code == 403 || m2_resp.status_code == 470 {
        return Err(AirPlayError::AuthFailed(format!(
            "Pair-Verify M1 rejected (HTTP {})",
            m2_resp.status_code
        )));
    }
    if m2_resp.status_code != 200 {
        return Err(AirPlayError::Rtsp {
            status: m2_resp.status_code,
            message: format!("Pair-Verify M1 failed: {}", m2_resp.reason),
        });
    }
    let m3 = pv.process_m2_build_m3(&m2_resp.body)?;
    let m4_resp = session.post_tlv_hkp("/pair-verify", 3, m3).await?;
    if m4_resp.status_code == 401 || m4_resp.status_code == 403 || m4_resp.status_code == 470 {
        return Err(AirPlayError::AuthFailed(format!(
            "Pair-Verify M3 rejected (HTTP {})",
            m4_resp.status_code
        )));
    }
    if m4_resp.status_code != 200 {
        return Err(AirPlayError::Rtsp {
            status: m4_resp.status_code,
            message: format!("Pair-Verify M3 failed: {}", m4_resp.reason),
        });
    }
    pv.process_m4(&m4_resp.body)
}

enum TransientAttempt {
    Paired(HapSessionKeys),
    AuthRejected { status: u16, tlv_error: Option<u8> },
    Backoff,
}

async fn try_transient_pair_setup(
    session: &mut RtspSession,
    secret: &str,
    send_pin_start: bool,
) -> Result<TransientAttempt> {
    if send_pin_start {
        let _ = session.post_pair_pin_start_hkp(4).await;
    }
    let mut ps = PairSetupClient::new_transient_with_secret(secret)?;
    let m1 = ps.build_m1();
    let m2_resp = session.post_tlv_hkp("/pair-setup", 4, m1).await?;
    if m2_resp.status_code == 401 || m2_resp.status_code == 403 || m2_resp.status_code == 470 {
        return Ok(TransientAttempt::AuthRejected {
            status: m2_resp.status_code,
            tlv_error: PairSetupClient::tlv_error_code(&m2_resp.body),
        });
    }
    if m2_resp.status_code != 200 {
        return Err(AirPlayError::Rtsp {
            status: m2_resp.status_code,
            message: format!("Pair-Setup M1 failed: {}", m2_resp.reason),
        });
    }
    if let Some(code) = PairSetupClient::tlv_error_code(&m2_resp.body) {
        if code == 0x03 {
            return Ok(TransientAttempt::Backoff);
        }
        if code == 0x02 || code == 0x06 {
            return Ok(TransientAttempt::AuthRejected {
                status: 200,
                tlv_error: Some(code),
            });
        }
    }
    let m3 = ps.process_m2_build_m3(&m2_resp.body)?;
    let m4_resp = session.post_tlv_hkp("/pair-setup", 4, m3).await?;
    if m4_resp.status_code == 401 || m4_resp.status_code == 403 || m4_resp.status_code == 470 {
        return Ok(TransientAttempt::AuthRejected {
            status: m4_resp.status_code,
            tlv_error: PairSetupClient::tlv_error_code(&m4_resp.body),
        });
    }
    if m4_resp.status_code != 200 {
        return Err(AirPlayError::Rtsp {
            status: m4_resp.status_code,
            message: format!("Pair-Setup M3 failed: {}", m4_resp.reason),
        });
    }
    if let Some(code) = PairSetupClient::tlv_error_code(&m4_resp.body) {
        if code == 0x03 {
            return Ok(TransientAttempt::Backoff);
        }
        if code == 0x02 || code == 0x06 {
            return Ok(TransientAttempt::AuthRejected {
                status: 200,
                tlv_error: Some(code),
            });
        }
    }
    let keys = ps.process_m4_transient(&m4_resp.body)?;
    Ok(TransientAttempt::Paired(keys))
}

impl AirPlay2Connection {
    pub fn dacp_peer(&self) -> (&str, &str) {
        (&self.session.active_remote, &self.session.dacp_id)
    }

    fn finalize_encrypted(
        device: DeviceDescriptor,
        ip: IpAddr,
        mut session: RtspSession,
        keys: HapSessionKeys,
        ssrc: u32,
    ) -> Result<Self> {
        let port = device.airplay_port;
        session.enable_encryption(keys.into_stream_cipher());
        tracing::info!("AirPlay2 paired with {ip}:{port}, control encryption enabled");

        let shared_audio_key = hkdf_sha512_32(
            &keys.shared_secret,
            b"Events-Salt",
            b"Events-Write-Encryption-Key",
        )?;
        let session_uuid = random_uuid_upper();

        Ok(Self {
            device,
            ip,
            session,
            keys,
            shared_audio_key,
            ssrc,
            session_uuid,
            event_stop_tx: None,
        })
    }

    pub async fn begin_connect_and_pair(
        device: DeviceDescriptor,
        ip: IpAddr,
        password: Option<&str>,
        data_dir: Option<&Path>,
    ) -> Result<ConnectOutcome> {
        let port = device.airplay_port;
        let ssrc: u32 = rand::random();
        let mut session = RtspSession::connect(SocketAddr::new(ip, port), ssrc).await?;

        // 1. GET /info to inspect live model, deviceID, and authentication statusFlags.
        let info_resp = session.request(RtspRequest::new("GET", "/info")).await?;
        let (live_model, status_flags, live_device_key) = info_resp
            .body_as_plist()
            .ok()
            .and_then(|v| {
                let d = v.as_dictionary()?;
                let model = d
                    .get("model")
                    .and_then(|x| x.as_string())
                    .unwrap_or("")
                    .to_string();
                let sf = d
                    .get("statusFlags")
                    .and_then(|x| x.as_unsigned_integer())
                    .unwrap_or(0);
                let key = d
                    .get("deviceID")
                    .and_then(|x| x.as_string())
                    .or_else(|| d.get("macAddress").and_then(|x| x.as_string()))
                    .or_else(|| d.get("pi").and_then(|x| x.as_string()))
                    .unwrap_or("")
                    .to_string();
                Some((model, sf, key))
            })
            .unwrap_or_default();

        let live_pw_required = (status_flags & 0x80) != 0 || device.password_required;
        // Bit 3 (0x08 = OneTimePairingRequired) / Bit 9 (0x200 = PINRequired) on Apple TV / AirPlay 2.
        let live_pin_required = (status_flags & 0x08) != 0 || (status_flags & 0x200) != 0;
        let is_homepod = live_model.starts_with("AudioAccessory") || device.is_homepod();
        let ip_str = ip.to_string();
        let device_key = if !live_device_key.is_empty() {
            live_device_key
        } else if !device.id.is_empty() {
            device.id.clone()
        } else {
            ip_str.clone()
        };

        tracing::info!(
            "AirPlay2 GET /info {ip}:{port} -> {} (model={live_model}, statusFlags=0x{status_flags:X}, pw={live_pw_required}, pin={live_pin_required}, key={device_key})",
            info_resp.status_code
        );

        // 2. Fast-path: reuse saved long-term Ed25519 pairing via POST /pair-verify (M1..M4).
        if password.is_none() {
            if let Some(dir) = data_dir {
                let store = PairingStore::new(dir);
                if let Some(record) = store.get(&[&device_key, &ip_str]) {
                    if let Some(seed) = record.signing_seed() {
                        tracing::info!(
                            "Trying persisted HAP Pair-Verify for {ip} ({device_key})"
                        );
                        match run_pair_verify(&mut session, &record.client_id_bytes(), seed).await {
                            Ok(keys) => {
                                return Ok(ConnectOutcome::Connected(Self::finalize_encrypted(
                                    device, ip, session, keys, ssrc,
                                )?));
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "Saved HAP Pair-Verify failed for {ip} ({device_key}): {e}; clearing stale pairing"
                                );
                                store.remove(&[&device_key, &ip_str]);
                                session = RtspSession::connect(SocketAddr::new(ip, port), ssrc).await?;
                            }
                        }
                    }
                }
            }
        }

        // 3. Password flow (HomePod / Apple TV "Require Password" in Home app).
        if live_pw_required && password.is_none() {
            tracing::info!("Receiver {ip} requires AirPlay access password (statusFlags=0x{status_flags:X}); prompting user without transient probe");
            return Ok(ConnectOutcome::NeedPassword { rejected: false });
        }

        if let Some(pw) = password {
            match try_transient_pair_setup(&mut session, pw, is_homepod).await? {
                TransientAttempt::Paired(keys) => {
                    return Ok(ConnectOutcome::Connected(Self::finalize_encrypted(
                        device, ip, session, keys, ssrc,
                    )?));
                }
                TransientAttempt::Backoff => {
                    return Err(AirPlayError::AuthBackoff(
                        "Receiver temporarily rate-limited password attempts (Backoff 0x03). Wait a few seconds and retry.".into(),
                    ));
                }
                TransientAttempt::AuthRejected { status, tlv_error } => {
                    tracing::warn!(
                        "AirPlay2 password rejected by {ip} (HTTP {status}, tlv_error={tlv_error:?})"
                    );
                    return Ok(ConnectOutcome::NeedPassword { rejected: true });
                }
            }
        }

        // 4. Known interactive PIN required (e.g. Apple TV statusFlags 0x08 / 0x200).
        if live_pin_required {
            let pin_resp = session.post_pair_pin_start_hkp(3).await?;
            tracing::info!(
                "AirPlay2 POST /pair-pin-start (HKP 3) for {ip} -> HTTP {}",
                pin_resp.status_code
            );
            return Ok(ConnectOutcome::NeedPin(PendingPinSession {
                device,
                ip,
                device_key,
                ssrc,
                session,
            }));
        }

        // 5. Default transient pairing ("3939").
        // CRITICAL: Never send POST /pair-pin-start before transient on non-HomePod receivers (e.g. Apple TV),
        // otherwise tvOS displays an on-screen PIN before we even know whether transient pairing is allowed.
        match try_transient_pair_setup(&mut session, "3939", is_homepod).await? {
            TransientAttempt::Paired(keys) => {
                Ok(ConnectOutcome::Connected(Self::finalize_encrypted(
                    device, ip, session, keys, ssrc,
                )?))
            }
            TransientAttempt::Backoff => Err(AirPlayError::AuthBackoff(
                "Receiver temporarily rate-limited pairing attempts (Backoff 0x03). Wait a few seconds and retry.".into(),
            )),
            TransientAttempt::AuthRejected { status, tlv_error } => {
                tracing::info!(
                    "Transient pairing rejected by {ip} (HTTP {status}, tlv_error={tlv_error:?}); escalating to interactive auth"
                );
                if live_pw_required {
                    return Ok(ConnectOutcome::NeedPassword { rejected: false });
                }
                // Re-open a clean RTSP TCP session and request on-screen PIN display (X-Apple-HKP: 3).
                let mut pin_session = RtspSession::connect(SocketAddr::new(ip, port), ssrc).await?;
                let pin_resp = pin_session.post_pair_pin_start_hkp(3).await?;
                tracing::info!(
                    "AirPlay2 POST /pair-pin-start (HKP 3) after transient rejection for {ip} -> HTTP {}",
                    pin_resp.status_code
                );
                Ok(ConnectOutcome::NeedPin(PendingPinSession {
                    device,
                    ip,
                    device_key,
                    ssrc,
                    session: pin_session,
                }))
            }
        }
    }

    pub async fn connect_and_pair(device: DeviceDescriptor, ip: IpAddr, pin: Option<&str>) -> Result<Self> {
        match Self::begin_connect_and_pair(device, ip, pin, None).await? {
            ConnectOutcome::Connected(conn) => Ok(conn),
            ConnectOutcome::NeedPassword { rejected: false } => {
                Err(AirPlayError::AuthRequired("PASSWORD".into()))
            }
            ConnectOutcome::NeedPassword { rejected: true } => {
                Err(AirPlayError::PasswordRejected("Password rejected".into()))
            }
            ConnectOutcome::NeedPin(_) => Err(AirPlayError::AuthRequired("PIN".into())),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn setup_realtime_ptp(
        &mut self,
        format: AudioFormat,
        ptp_clock_id: u64,
        group_uuid: &str,
        peer_ips: &[IpAddr],
        local_control_port: u16,
        latency_min_samples: u32,
        latency_max_samples: u32,
        start_seq: u16,
        start_rtptime: u32,
        target_id: u32,
        event_tx: Option<tokio::sync::mpsc::UnboundedSender<ReceiverEvent>>,
    ) -> Result<AirPlay2SetupResult> {
        let local_ip = self.session.local_addr()?.ip().to_string();
        let uri = self.session.session_uri.clone();

        // Phase 1 SETUP: session + PTP timingPeerInfo / timingPeerList
        let mut peer_info = Dictionary::new();
        peer_info.insert("ID".into(), Value::String(random_uuid_upper()));
        peer_info.insert("DeviceType".into(), Value::Integer(0.into()));
        peer_info.insert("ClockID".into(), Value::Integer((ptp_clock_id as i64).into()));
        peer_info.insert("SupportsClockPortMatchingOverride".into(), Value::Boolean(false));
        peer_info.insert(
            "Addresses".into(),
            Value::Array(vec![Value::String(local_ip.clone())]),
        );

        let mut p1 = Dictionary::new();
        p1.insert("deviceID".into(), Value::String("02:57:32:41:50:01".into()));
        p1.insert("macAddress".into(), Value::String("02:57:32:41:50:01".into()));
        p1.insert("name".into(), Value::String("AirStereo2".into()));
        p1.insert("sessionUUID".into(), Value::String(self.session_uuid.clone()));
        p1.insert("groupUUID".into(), Value::String(group_uuid.to_string()));
        p1.insert("timingProtocol".into(), Value::String("PTP".into()));
        p1.insert("isMultiSelectAirPlay".into(), Value::Boolean(true));
        p1.insert("groupContainsGroupLeader".into(), Value::Boolean(false));
        p1.insert("senderSupportsRelay".into(), Value::Boolean(false));
        p1.insert("timingPeerInfo".into(), Value::Dictionary(peer_info.clone()));
        p1.insert(
            "timingPeerList".into(),
            Value::Array(vec![Value::Dictionary(peer_info)]),
        );

        let mut buf1 = Vec::new();
        plist::to_writer_binary(&mut buf1, &Value::Dictionary(p1)).map_err(|e| AirPlayError::Rtsp {
            status: 0,
            message: format!("Serialize SETUP1 plist failed: {e}"),
        })?;
        let req1 = RtspRequest::new("SETUP", &uri).body("application/x-apple-binary-plist", buf1);
        let resp1 = self.session.request(req1).await?;
        if resp1.status_code != 200 {
            return Err(AirPlayError::Rtsp {
                status: resp1.status_code,
                message: format!("SETUP Phase 1 failed: {} {}", resp1.status_code, resp1.reason),
            });
        }
        let event_port = resp1
            .body_as_plist()
            .ok()
            .and_then(|v| v.as_dictionary()?.get("eventPort")?.as_unsigned_integer())
            .unwrap_or(0) as u16;
        tracing::info!("AirPlay2 SETUP1 OK for {} (eventPort={event_port})", self.ip);

        // SETPEERS before SETUP Phase 2 (including local IP!)
        let mut peers: Vec<Value> = peer_ips
            .iter()
            .map(|p| Value::String(p.to_string()))
            .collect();
        if !peers.iter().any(|v| v.as_string() == Some(local_ip.as_str())) {
            peers.push(Value::String(local_ip));
        }
        let mut pbuf = Vec::new();
        if plist::to_writer_binary(&mut pbuf, &Value::Array(peers)).is_ok() {
            let sp_req = RtspRequest::new("SETPEERS", &uri)
                .body("application/x-apple-binary-plist", pbuf);
            let sp_resp = self.session.request(sp_req).await?;
            tracing::info!("AirPlay2 SETPEERS {} -> {}", self.ip, sp_resp.status_code);
        }

        // Phase 2 SETUP: realtime audio stream (type=96, isMedia=true, asc=24B MagicCookie for ALAC)
        let mut stream = Dictionary::new();
        stream.insert("type".into(), Value::Integer(96.into()));
        stream.insert("audioMode".into(), Value::String("default".into()));
        stream.insert("isMedia".into(), Value::Boolean(true));
        stream.insert("ct".into(), Value::Integer(format.codec.airplay2_ct().into()));
        stream.insert(
            "audioFormat".into(),
            Value::Integer(format.codec.airplay2_audio_format(format.sample_rate).into()),
        );
        stream.insert("sr".into(), Value::Integer(format.sample_rate.hz().into()));
        stream.insert("spf".into(), Value::Integer(format.frames_per_packet.into()));
        stream.insert("shk".into(), Value::Data(self.shared_audio_key.to_vec()));
        stream.insert("controlPort".into(), Value::Integer((local_control_port as u64).into()));
        stream.insert("latencyMin".into(), Value::Integer((latency_min_samples as u64).into()));
        stream.insert(
            "latencyMax".into(),
            Value::Integer((latency_max_samples.max(latency_min_samples) as u64).into()),
        );
        stream.insert("supportsDynamicStreamID".into(), Value::Boolean(false));
        stream.insert("streamConnectionID".into(), Value::Integer((self.ssrc as u64).into()));
        if format.codec == AudioCodec::Alac {
            stream.insert(
                "asc".into(),
                Value::Data(alac_magic_cookie(format.sample_rate).to_vec()),
            );
        }

        let mut p2 = Dictionary::new();
        p2.insert(
            "streams".into(),
            Value::Array(vec![Value::Dictionary(stream)]),
        );
        let mut buf2 = Vec::new();
        plist::to_writer_binary(&mut buf2, &Value::Dictionary(p2)).map_err(|e| AirPlayError::Rtsp {
            status: 0,
            message: format!("Serialize SETUP2 plist failed: {e}"),
        })?;
        let req2 = RtspRequest::new("SETUP", &uri).body("application/x-apple-binary-plist", buf2);
        let resp2 = self.session.request(req2).await?;
        if resp2.status_code == 415 || resp2.status_code == 400 {
            return Err(AirPlayError::CodecUnsupported(format!(
                "Receiver rejected {} @ {} Hz (status {})",
                format.codec,
                format.sample_rate.hz(),
                resp2.status_code
            )));
        }
        if resp2.status_code != 200 {
            return Err(AirPlayError::Rtsp {
                status: resp2.status_code,
                message: format!("SETUP Phase 2 failed: {} {}", resp2.status_code, resp2.reason),
            });
        }
        let plist2 = resp2.body_as_plist()?;
        let streams = plist2
            .as_dictionary()
            .and_then(|d| d.get("streams"))
            .and_then(|s| s.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_dictionary())
            .ok_or_else(|| AirPlayError::Rtsp {
                status: 200,
                message: "SETUP Phase 2 response missing streams[0]".into(),
            })?;
        let data_port = streams
            .get("dataPort")
            .and_then(|v| v.as_unsigned_integer())
            .ok_or_else(|| AirPlayError::Rtsp {
                status: 200,
                message: "SETUP Phase 2 response missing dataPort".into(),
            })? as u16;
        let control_port = streams
            .get("controlPort")
            .and_then(|v| v.as_unsigned_integer())
            .unwrap_or(0) as u16;
        let latency_min_samples = streams
            .get("latencyMin")
            .and_then(|v| v.as_unsigned_integer())
            .unwrap_or(latency_min_samples as u64) as u32;
        tracing::info!(
            "AirPlay2 SETUP2 OK for {}: dataPort={data_port} controlPort={control_port} latencyMin={latency_min_samples}",
            self.ip
        );

        // Open encrypted Event Channel BEFORE RECORD (required by HomePod!)
        if event_port > 0 {
            self.start_event_channel(event_port, event_tx).await?;
        }

        // RECORD + FLUSH with Range and RTP-Info
        let rtp_info = format!("seq={start_seq};rtptime={start_rtptime}");
        let rec_req = RtspRequest::new("RECORD", &uri)
            .header("Range", "npt=0-")
            .header("RTP-Info", &rtp_info);
        let rec_resp = self.session.request(rec_req).await?;
        if rec_resp.status_code != 200 {
            return Err(AirPlayError::Rtsp {
                status: rec_resp.status_code,
                message: format!("RECORD failed: {} {}", rec_resp.status_code, rec_resp.reason),
            });
        }
        let flush_req = RtspRequest::new("FLUSH", &uri)
            .header("Range", "npt=0-")
            .header("RTP-Info", &rtp_info);
        let _ = self.session.request(flush_req).await;
        tracing::info!("AirPlay2 RECORD + FLUSH OK for {}", self.ip);

        Ok(AirPlay2SetupResult {
            rtp_target: RtpTarget {
                id: target_id,
                data_addr: SocketAddr::new(self.ip, data_port),
                control_addr: if control_port > 0 {
                    Some(SocketAddr::new(self.ip, control_port))
                } else {
                    None
                },
                cipher: RtpCipherMode::AirPlay2ChaCha20Poly1305 {
                    key: self.shared_audio_key,
                },
                ssrc: self.ssrc,
            },
            latency_min_samples,
            event_port,
        })
    }

    async fn start_event_channel(
        &mut self,
        event_port: u16,
        event_tx: Option<tokio::sync::mpsc::UnboundedSender<ReceiverEvent>>,
    ) -> Result<()> {
        let mut ev_conn = RtspConnection::connect(SocketAddr::new(self.ip, event_port), Duration::from_secs(5)).await?;
        // Event channel direction: receiver writes with Events-Write, reads with Events-Read ->
        // sender writes with Events-Read and reads with Events-Write!
        let (events_write, events_read) = self.keys.derive_events_keys()?;
        ev_conn.enable_encryption(HapStreamCipher::new(events_read, events_write));

        let (tx, mut rx) = tokio::sync::watch::channel(false);
        self.event_stop_tx = Some(tx);
        let ip = self.ip;
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = rx.changed() => break,
                    res = ev_conn.read_incoming_message(Duration::from_secs(15)) => {
                        match res {
                            Ok(Some((first_line, cseq, body))) => {
                                // Exact reply matching decompiled `events_channel.c 0x140057830`
                                let mut reply = String::from("RTSP/1.0 200 OK\r\nServer: AirTunes/550.10\r\n");
                                if let Some(cs) = cseq {
                                    reply.push_str(&format!("CSeq: {cs}\r\n"));
                                }
                                reply.push_str("\r\n");
                                let _ = ev_conn.write_raw(reply.as_bytes()).await;

                                if let Some(etx) = &event_tx {
                                    if let Some(vol_pct) = parse_event_volume(&body) {
                                        let _ = etx.send(ReceiverEvent::Volume(ip, vol_pct));
                                    }
                                    if let Some(cmd) = parse_event_remote_command(&first_line, &body) {
                                        let _ = etx.send(ReceiverEvent::RemoteCommand(ip, cmd));
                                    }
                                }

                                if first_line.starts_with("TEARDOWN") {
                                    tracing::warn!("Event channel received TEARDOWN from {ip}");
                                    if let Some(etx) = &event_tx {
                                        let _ = etx.send(ReceiverEvent::Preempted(ip));
                                    }
                                    break;
                                }
                            }
                            Ok(None) => continue,
                            Err(e) => {
                                if !*rx.borrow() {
                                    tracing::warn!("Event channel closed unexpectedly for {ip} ({e})");
                                    if let Some(etx) = &event_tx {
                                        let _ = etx.send(ReceiverEvent::Preempted(ip));
                                    }
                                }
                                break;
                            }
                        }
                    }
                }
            }
        });
        Ok(())
    }

    pub async fn set_volume(&mut self, volume_0_to_1: f32) -> Result<()> {
        let db = if volume_0_to_1 <= 0.001 {
            -144.0f32
        } else {
            -30.0 + volume_0_to_1.clamp(0.0, 1.0) * 30.0
        };
        let uri = self.session.session_uri.clone();
        let req = RtspRequest::new("SET_PARAMETER", &uri)
            .body("text/parameters", format!("volume: {db:.6}\r\n").into_bytes());
        crate::check_volume_status(self.session.request(req).await?.status_code)
    }

    pub async fn get_volume_percent(&mut self) -> Result<Option<i32>> {
        let uri = self.session.session_uri.clone();
        let req = RtspRequest::new("GET_PARAMETER", &uri)
            .body("text/parameters", b"volume\r\n".to_vec());
        let resp = self.session.request_with_timeout(req, Duration::from_millis(1500)).await?;
        if resp.status_code != 200 {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&resp.body);
        for line in text.lines() {
            if let Some((_, val)) = line.split_once(':').filter(|(key, _)| key.trim().eq_ignore_ascii_case("volume")) {
                if let Ok(db) = val.trim().parse::<f32>() {
                    if !(-144.0..=0.0).contains(&db) { continue; }
                    let pct = if db <= -140.0 {
                        0
                    } else {
                        (((db + 30.0) / 30.0).clamp(0.0, 1.0) * 100.0).round() as i32
                    };
                    return Ok(Some(pct));
                }
            }
        }
        Ok(None)
    }

    pub async fn feedback_rtt_ms(&mut self) -> Result<f64> {
        let t0 = Instant::now();
        let req = RtspRequest::new("POST", "/feedback");
        // Conservative 4s timeout for periodic LAN keepalive (normal RTT 2-30ms),
        // followed by probe_receiver_info (1.5s) before declaring offline.
        let resp = self
            .session
            .request_with_timeout(req, Duration::from_secs(4))
            .await?;
        let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if resp.status_code != 200 {
            return Err(AirPlayError::Rtsp {
                status: resp.status_code,
                message: format!("Feedback returned {}", resp.status_code),
            });
        }
        Ok(rtt_ms)
    }

    pub fn stop_event_channel(&mut self) {
        if let Some(tx) = self.event_stop_tx.take() {
            let _ = tx.send(true);
        }
    }

    pub async fn teardown(&mut self) -> Result<()> {
        self.stop_event_channel();
        let uri = self.session.session_uri.clone();
        let req = RtspRequest::new("TEARDOWN", &uri);
        let _ = self
            .session
            .request_with_timeout(req, Duration::from_millis(1200))
            .await;
        Ok(())
    }
}

fn random_uuid_upper() -> String {
    format!(
        "{:08X}-{:04X}-4{:03X}-8{:03X}-{:012X}",
        rand::random::<u32>(),
        rand::random::<u16>(),
        rand::random::<u16>() & 0x0FFF,
        rand::random::<u16>() & 0x0FFF,
        rand::random::<u64>() & 0xFFFF_FFFF_FFFF
    )
}
