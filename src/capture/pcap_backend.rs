use anyhow::anyhow;
use async_trait::async_trait;
use pcap::{Active, Capture, ConnectionStatus, Device, Linktype};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use crate::capture::{CaptureBackend, CaptureError, PORT_RANGE, Result};

/// How packets from a device are framed, i.e. what comes before the IP header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Framing {
    /// Passed through as is.
    Ethernet,
    /// No link layer. Used by tunnel devices such as WireGuard, Tailscale and other VPNs.
    RawIp,
    /// A 4 byte address family. Used by loopback and tunnel devices on macOS and the BSDs.
    AddressFamily,
}

impl Framing {
    fn from_linktype(linktype: Linktype) -> Self {
        match linktype.0 {
            // DLT_RAW is 12 or 14 depending on the platform, LINKTYPE_RAW is 101.
            12 | 14 | 101 => Self::RawIp,
            // DLT_NULL and DLT_LOOP
            0 | 108 => Self::AddressFamily,
            _ => Self::Ethernet,
        }
    }

    /// Converts a captured packet to an Ethernet frame, which is the only framing the packet
    /// parser understands. Returns `None` if the packet is not IP.
    fn to_ethernet(self, data: &[u8]) -> Option<Vec<u8>> {
        let ip = match self {
            Self::Ethernet => return Some(data.to_vec()),
            Self::RawIp => data,
            Self::AddressFamily => data.get(4..)?,
        };

        let ether_type: [u8; 2] = match ip.first()? >> 4 {
            4 => [0x08, 0x00],
            6 => [0x86, 0xdd],
            _ => return None,
        };

        // The MAC addresses are never looked at, so leave them zeroed.
        let mut frame = Vec::with_capacity(14 + ip.len());
        frame.extend_from_slice(&[0; 12]);
        frame.extend_from_slice(&ether_type);
        frame.extend_from_slice(ip);
        Some(frame)
    }
}

pub struct PcapBackend {
    packet_rx: UnboundedReceiver<Result<Vec<u8>>>,
}

impl PcapBackend {
    fn get_device_identifier(device: &Device) -> String {
        format!(
            "{} (desc {})",
            device.name,
            device.desc.as_deref().unwrap_or("None")
        )
    }

    fn should_capture_on_device(device: &Device) -> bool {
        device.flags.connection_status == ConnectionStatus::Connected
    }

    pub fn new() -> Result<Self> {
        // 1. Find all devices
        let devices = Device::list().map_err(|e| CaptureError::Capture {
            has_captured: false,
            error: e.into(),
        })?;

        tracing::info!("Found {} available devices", devices.len());
        for (i, device) in devices.iter().enumerate() {
            tracing::info!(
                "Available device {}/{}: {}, details: {:?}",
                i + 1,
                devices.len(),
                PcapBackend::get_device_identifier(device),
                device
            );
        }

        // 2. Try to set up capture on all of them (we expect some of them to fail)
        let mut successful_captures = Vec::new();
        let filter_expression = format!("udp and portrange {}-{}", PORT_RANGE.0, PORT_RANGE.1);

        for device in devices {
            if !Self::should_capture_on_device(&device) {
                tracing::info!(
                    "Excluded device {} from capture",
                    PcapBackend::get_device_identifier(&device)
                );
                continue;
            }

            match Self::setup_device_capture(device, &filter_expression) {
                Ok(capture) => {
                    successful_captures.push(capture);
                }
                Err(_) => {
                    // Ignore; we probably shouldn't have captured on that device anyways
                }
            }
        }

        // 3. Handle capture results
        if successful_captures.is_empty() {
            return Err(CaptureError::Capture {
                has_captured: false,
                error: anyhow!("No capture device available"),
            });
        }

        tracing::info!("Capturing on {} devices:", successful_captures.len());
        for (i, (device_identifier, _)) in successful_captures.iter().enumerate() {
            tracing::info!(
                "Capture device {}/{}: {}",
                i + 1,
                successful_captures.len(),
                device_identifier
            );
        }

        // 4. Set up packet loops for each successful capture
        let (packet_tx, packet_rx) = mpsc::unbounded_channel();

        for (device_identifier, capture) in successful_captures {
            let packet_tx = packet_tx.clone();
            std::thread::spawn(move || Self::packet_loop(capture, packet_tx, device_identifier));
        }

        Ok(Self { packet_rx })
    }

    fn setup_device_capture(
        device: Device,
        filter_expression: &str,
    ) -> Result<(String, Capture<Active>)> {
        let device_identifier = Self::get_device_identifier(&device);

        let mut capture = Capture::from_device(device)
            .map_err(|e| CaptureError::Capture {
                has_captured: false,
                error: e.into(),
            })?
            .immediate_mode(true)
            .open()
            .map_err(|e| CaptureError::Capture {
                has_captured: false,
                error: e.into(),
            })?;

        capture
            .filter(filter_expression, true)
            .map_err(|e| CaptureError::Filter(e.into()))?;

        Ok((device_identifier, capture))
    }

    fn packet_loop(
        mut capture: Capture<Active>,
        packet_tx: UnboundedSender<Result<Vec<u8>>>,
        device_identifier: String,
    ) {
        let framing = Framing::from_linktype(capture.get_datalink());
        tracing::info!("Device {} uses {:?} framing", device_identifier, framing);

        let mut has_captured = false;
        loop {
            match capture.next_packet() {
                Ok(packet) => {
                    has_captured = true;
                    let Some(frame) = framing.to_ethernet(packet.data) else {
                        continue;
                    };
                    if packet_tx.send(Ok(frame)).is_err() {
                        // If the `PcapBackend` is dropped, the receiver side will be dropped, and
                        // `send` will return an error.  This is a signal to terminate this thread.
                        tracing::info!(
                            "Packet loop for device {} ending (has_captured: {}): channel closed",
                            device_identifier,
                            has_captured
                        );
                        break;
                    }
                }
                Err(pcap::Error::TimeoutExpired) => {
                    // No packets arrived within the read timeout window (common on Windows/Npcap
                    // for idle devices); this is expected and not fatal, so keep polling.
                    continue;
                }
                Err(err) => {
                    tracing::info!(
                        "Packet loop for device {} ending (has_captured: {}): capture error: {}",
                        device_identifier,
                        has_captured,
                        err
                    );
                    let _ = packet_tx.send(Err(CaptureError::Capture {
                        has_captured,
                        error: err.into(),
                    }));
                    break;
                }
            }
        }
    }
}

#[async_trait]
impl CaptureBackend for PcapBackend {
    async fn next_packet(&mut self) -> Result<Vec<u8>> {
        match self.packet_rx.recv().await {
            Some(Ok(packet)) => Ok(packet),
            Some(Err(err)) => Err(err),
            None => Err(CaptureError::CaptureClosed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ethernet_is_passed_through() {
        let framing = Framing::from_linktype(Linktype(1));
        assert_eq!(framing.to_ethernet(&[1, 2, 3]), Some(vec![1, 2, 3]));
    }

    #[test]
    fn raw_ip_gets_an_ethernet_header() {
        for linktype in [12, 14, 101] {
            let framing = Framing::from_linktype(Linktype(linktype));

            let v4 = framing.to_ethernet(&[0x45, 0xaa]).unwrap();
            assert_eq!(v4[12..], [0x08, 0x00, 0x45, 0xaa]);

            let v6 = framing.to_ethernet(&[0x60, 0xbb]).unwrap();
            assert_eq!(v6[12..], [0x86, 0xdd, 0x60, 0xbb]);
        }
    }

    #[test]
    fn address_family_is_replaced_by_an_ethernet_header() {
        for linktype in [0, 108] {
            let framing = Framing::from_linktype(Linktype(linktype));
            let frame = framing.to_ethernet(&[2, 0, 0, 0, 0x45, 0xaa]).unwrap();
            assert_eq!(frame[12..], [0x08, 0x00, 0x45, 0xaa]);
        }
    }

    #[test]
    fn non_ip_packets_are_dropped() {
        assert_eq!(Framing::RawIp.to_ethernet(&[]), None);
        assert_eq!(Framing::RawIp.to_ethernet(&[0x10]), None);
        assert_eq!(Framing::AddressFamily.to_ethernet(&[2, 0]), None);
    }
}
