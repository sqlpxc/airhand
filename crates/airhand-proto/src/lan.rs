//! 局域网 UDP 发现消息与 QUIC 引导消息。

use minicbor::{Decode, Encode};

/// 单个 UDP 发现消息的最大载荷。
pub const MAX_DISCOVERY_PACKET: usize = 1024;

#[derive(Encode, Decode, Debug, PartialEq, Eq)]
pub enum LanProbe {
    #[n(0)]
    Discover {
        #[n(0)]
        version: u16,
        #[cbor(n(1), with = "minicbor::bytes")]
        nonce: [u8; 16],
    },
    #[n(1)]
    Resolve {
        #[n(0)]
        version: u16,
        #[cbor(n(1), with = "minicbor::bytes")]
        nonce: [u8; 16],
        #[cbor(n(2), with = "minicbor::bytes")]
        code_tag: Option<[u8; 16]>,
        #[cbor(n(3), with = "minicbor::bytes")]
        host_key_hash: Option<[u8; 16]>,
    },
}

#[derive(Encode, Decode, Debug, PartialEq, Eq)]
#[cbor(map)]
pub struct LanAnnouncement {
    #[n(0)]
    pub version: u16,
    #[cbor(n(1), with = "minicbor::bytes")]
    pub nonce: [u8; 16],
    #[n(2)]
    pub host_name: String,
    #[n(3)]
    pub host_os: String,
    #[n(4)]
    pub port: u16,
    #[cbor(n(5), with = "minicbor::bytes")]
    pub host_key_hash: [u8; 16],
}

#[derive(Encode, Decode, Debug, PartialEq, Eq)]
#[cbor(map)]
pub struct LanConnect {
    #[n(0)]
    pub version: u16,
    /// 编码后的 `HandshakeInit`，最多 [`crate::handshake::MAX_MSG`] 字节。
    #[cbor(n(1), with = "minicbor::bytes")]
    pub init: Vec<u8>,
}

#[derive(Encode, Decode, Debug, PartialEq, Eq)]
pub enum LanReply {
    #[n(0)]
    Accepted {
        #[n(0)]
        session_id: u64,
        #[n(1)]
        host_name: String,
        #[n(2)]
        host_os: String,
    },
    #[n(1)]
    Rejected {
        #[n(0)]
        reason: LanReject,
    },
}

#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanReject {
    #[n(0)]
    Incompatible {
        #[n(0)]
        host: u16,
    },
    #[n(1)]
    HostBusy,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LAN_VERSION, framing};

    #[test]
    fn discovery_round_trip() {
        let nonce = [42; 16];
        for msg in [LanProbe::Discover {
            version: LAN_VERSION,
            nonce,
        }]
        .into_iter()
        .chain([None, Some([1; 16])].into_iter().flat_map(|code_tag| {
            [None, Some([2; 16])].map(|host_key_hash| LanProbe::Resolve {
                version: LAN_VERSION,
                nonce,
                code_tag,
                host_key_hash,
            })
        })) {
            let bytes = minicbor::to_vec(&msg).unwrap();
            assert!(bytes.len() <= MAX_DISCOVERY_PACKET);
            assert_eq!(framing::decode_known::<LanProbe>(&bytes).unwrap(), msg);
        }
        let msg = LanAnnouncement {
            version: LAN_VERSION,
            nonce,
            host_name: "被控端".into(),
            host_os: "test".into(),
            port: 4434,
            host_key_hash: [3; 16],
        };
        let bytes = minicbor::to_vec(&msg).unwrap();
        assert!(bytes.len() <= MAX_DISCOVERY_PACKET);
        assert_eq!(
            framing::decode_known::<LanAnnouncement>(&bytes).unwrap(),
            msg
        );
    }

    #[test]
    fn connect_round_trip() {
        let msg = LanConnect {
            version: LAN_VERSION,
            init: vec![0, 1, 255],
        };
        assert_eq!(
            framing::decode_known::<LanConnect>(&minicbor::to_vec(&msg).unwrap()).unwrap(),
            msg
        );
    }

    #[test]
    fn replies_round_trip() {
        for msg in [
            LanReply::Accepted {
                session_id: u64::MAX,
                host_name: "被控端".into(),
                host_os: "test".into(),
            },
            LanReply::Rejected {
                reason: LanReject::Incompatible { host: LAN_VERSION },
            },
            LanReply::Rejected {
                reason: LanReject::HostBusy,
            },
        ] {
            assert_eq!(
                framing::decode_known::<LanReply>(&minicbor::to_vec(&msg).unwrap()).unwrap(),
                msg
            );
        }
    }

    #[test]
    fn lan_quality_uses_a_separate_bitrate_limit() {
        use crate::session::QualitySettings;

        for (input, relay, lan) in [
            (0, 100, 100),
            (300_000, 100_000, 300_000),
            (500_000, 100_000, 500_000),
            (u32::MAX, 100_000, 500_000),
        ] {
            let settings = QualitySettings {
                bitrate_kbps: input,
                ..QualitySettings::default()
            };
            assert_eq!(settings.sanitized().bitrate_kbps, relay);
            assert_eq!(settings.sanitized_lan().bitrate_kbps, lan);
        }
    }
}
