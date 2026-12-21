//! Table of UniFi switch models the bridge can impersonate, and the rule that
//! picks one from the port layout declared by a backend.
//!
//! Only models known to the UniFi Network Application's device database are
//! listed (checked against Network 10.x `bundles.json`/`uidb.json`). The choice
//! is purely data-driven: no backend-specific branches.

use crate::backend::{HardwareInfo, PortMedia};

/// One impersonable UniFi switch model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnifiModel {
    /// Model code sent in the inform `model` field (e.g. `USLP8P`).
    pub code: &'static str,
    /// Human name, for logs and docs.
    pub display: &'static str,
    /// Number of RJ45 ports (numbered first).
    pub copper: u16,
    /// Max speed of the RJ45 ports, Mbit/s.
    pub copper_mbps: u32,
    /// Number of SFP/SFP+ cages (numbered after the RJ45 ports).
    pub sfp: u16,
    /// Max speed of the cages, Mbit/s.
    pub sfp_mbps: u32,
    pub poe: bool,
}

impl UnifiModel {
    pub fn port_count(&self) -> usize {
        usize::from(self.copper + self.sfp)
    }

    /// `(media, max speed)` of a 1-based port of the impersonated model.
    pub fn port(&self, index: u16) -> Option<(PortMedia, u32)> {
        if index == 0 {
            None
        } else if index <= self.copper {
            Some((PortMedia::Copper, self.copper_mbps))
        } else if index <= self.copper + self.sfp {
            Some((PortMedia::Sfp, self.sfp_mbps))
        } else {
            None
        }
    }
}

const G: u32 = 1_000;
const XG: u32 = 10_000;

/// Known models. Keep sorted by port count.
pub const MODELS: &[UnifiModel] = &[
    UnifiModel {
        code: "USMINI",
        display: "USW Flex Mini",
        copper: 5,
        copper_mbps: G,
        sfp: 0,
        sfp_mbps: 0,
        poe: false,
    },
    UnifiModel {
        code: "USF5P",
        display: "USW Flex",
        copper: 5,
        copper_mbps: G,
        sfp: 0,
        sfp_mbps: 0,
        poe: true,
    },
    UnifiModel {
        code: "US8",
        display: "US 8",
        copper: 8,
        copper_mbps: G,
        sfp: 0,
        sfp_mbps: 0,
        poe: false,
    },
    UnifiModel {
        code: "USL8LP",
        display: "USW Lite 8 PoE",
        copper: 8,
        copper_mbps: G,
        sfp: 0,
        sfp_mbps: 0,
        poe: true,
    },
    UnifiModel {
        code: "USL8A",
        display: "USW Aggregation",
        copper: 0,
        copper_mbps: 0,
        sfp: 8,
        sfp_mbps: XG,
        poe: false,
    },
    UnifiModel {
        code: "US8P150",
        display: "US 8 PoE 150W",
        copper: 8,
        copper_mbps: G,
        sfp: 2,
        sfp_mbps: G,
        poe: true,
    },
    UnifiModel {
        code: "USLP8P",
        display: "USW Pro 8 PoE",
        copper: 8,
        copper_mbps: G,
        sfp: 2,
        sfp_mbps: XG,
        poe: true,
    },
    UnifiModel {
        code: "US68P",
        display: "USW Enterprise 8 PoE",
        copper: 8,
        copper_mbps: 2_500,
        sfp: 2,
        sfp_mbps: XG,
        poe: true,
    },
    UnifiModel {
        code: "USL16LP",
        display: "USW Lite 16 PoE",
        copper: 16,
        copper_mbps: G,
        sfp: 0,
        sfp_mbps: 0,
        poe: true,
    },
    UnifiModel {
        code: "USL16P",
        display: "USW 16 PoE",
        copper: 16,
        copper_mbps: G,
        sfp: 2,
        sfp_mbps: G,
        poe: true,
    },
    UnifiModel {
        code: "USL24",
        display: "USW 24",
        copper: 24,
        copper_mbps: G,
        sfp: 2,
        sfp_mbps: G,
        poe: false,
    },
    UnifiModel {
        code: "USL24P",
        display: "USW 24 PoE",
        copper: 24,
        copper_mbps: G,
        sfp: 2,
        sfp_mbps: G,
        poe: true,
    },
    UnifiModel {
        code: "USL48",
        display: "USW 48",
        copper: 48,
        copper_mbps: G,
        sfp: 4,
        sfp_mbps: G,
        poe: false,
    },
];

/// Look a model up by code (case-insensitive).
pub fn by_code(code: &str) -> Option<&'static UnifiModel> {
    MODELS.iter().find(|m| m.code.eq_ignore_ascii_case(code))
}

/// Pick the best model for a hardware description.
///
/// Rules, in order:
/// 1. the port count must be equal (ports are reported 1:1, never merged/split);
/// 2. minimise the difference in the number of *fast* ports (> 1 Gbit/s);
/// 3. minimise the number of ports whose speed class differs position by position;
/// 4. prefer the same PoE capability;
/// 5. prefer the same medium (RJ45 vs cage) position by position;
/// 6. first in table order.
pub fn select(hw: &HardwareInfo) -> Option<&'static UnifiModel> {
    let fast_hw = hw.ports.iter().filter(|p| p.max_speed_mbps > G).count();
    MODELS
        .iter()
        .filter(|m| m.port_count() == hw.port_count())
        .min_by_key(|m| {
            let fast_m = (1..=m.copper + m.sfp)
                .filter(|i| m.port(*i).is_some_and(|(_, s)| s > G))
                .count();
            let mut class_mismatch = 0usize;
            let mut media_mismatch = 0usize;
            for p in &hw.ports {
                if let Some((media, speed)) = m.port(p.index) {
                    if (speed > G) != (p.max_speed_mbps > G) {
                        class_mismatch += 1;
                    }
                    if media != p.media {
                        media_mismatch += 1;
                    }
                }
            }
            (
                fast_hw.abs_diff(fast_m),
                class_mismatch,
                usize::from(m.poe != hw.poe),
                media_mismatch,
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::PortSpec;

    fn hw(speeds: &[u32]) -> HardwareInfo {
        HardwareInfo {
            vendor: "test".into(),
            model: "test".into(),
            poe: false,
            ports: speeds
                .iter()
                .enumerate()
                .map(|(i, s)| PortSpec {
                    index: i as u16 + 1,
                    media: PortMedia::Copper,
                    max_speed_mbps: *s,
                })
                .collect(),
        }
    }

    #[test]
    fn eight_gig_plus_two_multigig_picks_pro_8() {
        // GS810EMX layout: 2 x 10G (ports 1-2) + 8 x 1G.
        let mut s = vec![XG, XG];
        s.extend([G; 8]);
        assert_eq!(select(&hw(&s)).unwrap().code, "USLP8P");
        // Same counts with the fast ports last (GS110EMX layout).
        let mut s = vec![G; 8];
        s.extend([XG, XG]);
        assert_eq!(select(&hw(&s)).unwrap().code, "USLP8P");
    }

    #[test]
    fn ten_gig_ports_picks_us8_150() {
        assert_eq!(select(&hw(&[G; 10])).unwrap().code, "US8P150");
    }

    #[test]
    fn plain_eight_and_five_port_switches() {
        assert_eq!(select(&hw(&[G; 8])).unwrap().code, "US8");
        assert_eq!(select(&hw(&[G; 5])).unwrap().code, "USMINI");
    }

    #[test]
    fn unsupported_count_returns_none() {
        assert!(select(&hw(&[G; 7])).is_none());
    }

    #[test]
    fn every_model_is_consistent() {
        for m in MODELS {
            assert!(m.port_count() > 0, "{}", m.code);
            assert!(by_code(m.code).is_some());
            assert_eq!(m.port(0), None);
            assert!(m.port(m.copper + m.sfp + 1).is_none());
        }
    }
}
