//! This computer's KDE Connect identity: a private key, a self-signed
//! certificate, and the device ID they stand for. Like the Mac app and KDE
//! Connect itself, the key is a file only this user can read.

use openssl::asn1::Asn1Time;
use openssl::bn::BigNum;
use openssl::ec::{EcGroup, EcKey};
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::{PKey, Private};
use openssl::x509::{X509Name, X509};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicU16, Ordering};

use crate::packet::{Packet, INCOMING, OUTGOING, PROTOCOL_VERSION};

pub struct Identity {
    pub id: String,
    pub name: Mutex<String>,
    pub kind: &'static str,
    pub key: PKey<Private>,
    pub certificate: X509,
    pub fingerprint: String,
    /// The port the listener got; 1716 may be taken by KDE Connect.
    pub tcp_port: AtomicU16,
}

pub type AnyResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

impl Identity {
    pub fn load(folder: &Path, name: Option<String>) -> AnyResult<Self> {
        crate::paths::private_dir(folder)?;
        let (key_file, certificate_file) = (folder.join("privateKey.pem"), folder.join("certificate.pem"));
        let stored = match (std::fs::read(&key_file), std::fs::read(&certificate_file)) {
            (Ok(key), Ok(certificate)) => Self::parse(&key, &certificate),
            (Err(a), Err(b)) if a.kind() == std::io::ErrorKind::NotFound && b.kind() == std::io::ErrorKind::NotFound => None,
            // A half-written or unreadable identity is kept aside, not overwritten.
            _ => None,
        };
        let (key, certificate) = match stored {
            Some(pair) => pair,
            None => {
                for file in [&key_file, &certificate_file] {
                    if file.exists() {
                        let aside = file.with_extension(format!("broken-{}", crate::util::now() as i64));
                        std::fs::rename(file, aside)?;
                    }
                }
                let (key, certificate) = Self::generate()?;
                crate::paths::write_private(&key_file, &key.private_key_to_pem_pkcs8()?)?;
                crate::paths::write_private(&certificate_file, &certificate.to_pem()?)?;
                (key, certificate)
            }
        };
        let id = common_name(&certificate).filter(|id| crate::packet::valid_id(id)).ok_or("the certificate has no device ID")?;
        let has_battery = crate::battery::read().is_some();
        Ok(Self {
            id,
            name: Mutex::new(name.unwrap_or_else(default_name)),
            kind: if has_battery { "laptop" } else { "desktop" },
            fingerprint: fingerprint(&certificate).to_uppercase(),
            key,
            certificate,
            tcp_port: AtomicU16::new(1716),
        })
    }

    fn parse(key: &[u8], certificate: &[u8]) -> Option<(PKey<Private>, X509)> {
        let key = PKey::private_key_from_pem(key).ok()?;
        let certificate = X509::from_pem(certificate).ok()?;
        certificate.public_key().ok()?.public_eq(&key).then_some((key, certificate))
    }

    fn generate() -> AnyResult<(PKey<Private>, X509)> {
        let id = crate::util::token(16);
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
        let key = PKey::from_ec_key(EcKey::generate(&group)?)?;
        let mut name = X509Name::builder()?;
        name.append_entry_by_text("CN", &id)?;
        name.append_entry_by_text("O", "KDE")?;
        name.append_entry_by_text("OU", "KDE Connect")?;
        let name = name.build();
        let mut builder = X509::builder()?;
        builder.set_version(2)?;
        let serial = BigNum::from_hex_str(&format!("1{}", crate::util::token(8)))?.to_asn1_integer()?;
        builder.set_serial_number(&serial)?;
        builder.set_subject_name(&name)?;
        builder.set_issuer_name(&name)?;
        let year = 365 * 24 * 3600;
        let start = crate::util::now() as i64 - year;
        builder.set_not_before(&*Asn1Time::from_unix(start)?)?;
        builder.set_not_after(&*Asn1Time::from_unix(start + 11 * year)?)?;
        builder.set_pubkey(&key)?;
        builder.sign(&key, MessageDigest::sha256())?;
        Ok((key, builder.build()))
    }

    fn body(&self) -> Value {
        json!({
            "deviceId": self.id,
            "deviceName": self.name.lock().clone(),
            "deviceType": self.kind,
            "protocolVersion": PROTOCOL_VERSION,
        })
    }

    /// Announces this computer over UDP.
    pub fn announcement(&self) -> Vec<u8> {
        let mut body = self.body();
        body["tcpPort"] = json!(self.tcp_port.load(Ordering::Relaxed));
        Packet::new("kdeconnect.identity", body).wire()
    }

    /// Opens a connection, before encryption starts.
    pub fn hello(&self, target: &str) -> Vec<u8> {
        let mut body = self.body();
        body["targetDeviceId"] = json!(target);
        body["targetProtocolVersion"] = json!(PROTOCOL_VERSION);
        Packet::new("kdeconnect.identity", body).wire()
    }

    /// The full identity, sent once the connection is encrypted.
    pub fn full(&self) -> Packet {
        let mut body = self.body();
        body["incomingCapabilities"] = json!(INCOMING);
        body["outgoingCapabilities"] = json!(OUTGOING);
        Packet::new("kdeconnect.identity", body)
    }
}

pub fn default_name() -> String {
    let pretty = std::fs::read_to_string("/etc/machine-info").ok().and_then(|text| {
        let line = text.lines().find_map(|l| l.strip_prefix("PRETTY_HOSTNAME=").map(str::to_owned))?;
        Some(line.trim().trim_matches('"').to_string()).filter(|n| !n.is_empty())
    });
    pretty
        .or_else(|| std::fs::read_to_string("/proc/sys/kernel/hostname").ok().map(|n| n.trim().to_string()))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "Linux".into())
}

fn common_name(certificate: &X509) -> Option<String> {
    let entry = certificate.subject_name().entries_by_nid(Nid::COMMONNAME).next()?;
    String::from_utf8(entry.data().as_slice().to_vec()).ok()
}

/// SHA-256 of the certificate, lowercase hex with colons.
pub fn fingerprint(certificate: &X509) -> String {
    let digest = certificate.digest(MessageDigest::sha256()).map(|d| d.to_vec()).unwrap_or_default();
    digest.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
}

/// The code both screens show while pairing: from both public keys and the
/// request's timestamp, so a machine in the middle can't show the same one.
pub fn pairing_code(ours: &X509, theirs: &X509, timestamp: i64) -> Option<String> {
    let mut keys = [ours.public_key().ok()?.public_key_to_der().ok()?, theirs.public_key().ok()?.public_key_to_der().ok()?];
    keys.sort_by(|a, b| b.cmp(a));
    let mut hash = openssl::sha::Sha256::new();
    hash.update(&keys[0]);
    hash.update(&keys[1]);
    hash.update(timestamp.to_string().as_bytes());
    Some(crate::util::hex(&hash.finish())[..8].to_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_survives_a_restart() {
        let folder = std::env::temp_dir().join(format!("nearo-test-{}", crate::util::token(6)));
        let first = Identity::load(&folder, None).unwrap();
        let second = Identity::load(&folder, None).unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(first.fingerprint, second.fingerprint);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(folder.join("privateKey.pem")).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn both_sides_compute_the_same_code() {
        let (_, a) = Identity::generate().unwrap();
        let (_, b) = Identity::generate().unwrap();
        assert_eq!(pairing_code(&a, &b, 1_700_000_000), pairing_code(&b, &a, 1_700_000_000));
        assert_ne!(pairing_code(&a, &b, 1_700_000_000), pairing_code(&a, &b, 1_700_000_001));
    }
}
