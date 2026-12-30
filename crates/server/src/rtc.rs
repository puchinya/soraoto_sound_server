//! The WebRTC side of the line of a device (spec §71.9). The device offers, and the server answers.
use crate::{config::random, line, traffic::Route};
use bytes::BytesMut;
use protocol::{HEAD, PART};
use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};
use rtc::ice::mdns::MulticastDnsMode;
use tokio::sync::{mpsc, watch};
use webrtc::{
    data_channel::{DataChannel, DataChannelEvent},
    error::Result,
    peer_connection::{
        PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder, RTCIceCandidateInit, RTCIceCandidateType, RTCIceGatheringState, RTCIceServer, RTCPeerConnectionIceEvent, RTCSessionDescription,
        SettingEngineBuilder,
    },
};

/// What waits to go out. More would hold up the small messages, and the start of a line gets slow.
const WAITS: usize = 256 << 10;
/// The same while somebody plays.
const WAITS_LIVE: usize = 32 << 10;
/// How long an answer may wait for all ways to this computer.
const GATHER: Duration = Duration::from_secs(3);
/// The name of the one channel.
const LABEL: &str = "line";

pub type Channel = Arc<dyn DataChannel>;

struct Handler {
    /// None when there are no more.
    found: mpsc::UnboundedSender<Option<String>>,
    gathered: watch::Sender<bool>,
    channel: mpsc::Sender<Channel>,
}
#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        if let Ok(c) = event.candidate.to_json() {
            let _ = self.found.send(Some(c.candidate));
        }
    }
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        let done = state == RTCIceGatheringState::Complete;
        self.gathered.send_replace(done);
        if done {
            let _ = self.found.send(None);
        }
    }
    async fn on_data_channel(&self, channel: Channel) {
        let right = matches!(channel.label().await.as_deref(), Ok(LABEL)) && matches!(channel.ordered().await, Ok(true)) && matches!(channel.max_retransmits().await, Ok(None)) && matches!(channel.max_packet_life_time().await, Ok(None));
        if !right || self.channel.try_send(channel.clone()).is_err() {
            let _ = channel.close().await;
        }
    }
}

pub struct Rtc {
    pc: Arc<dyn PeerConnection>,
    gathered: watch::Receiver<bool>,
    /// The addresses of the device at a relay.
    relays: Mutex<HashSet<SocketAddr>>,
    /// The credentials of the next generation of ways, which the device has to know before they are used.
    next: Arc<Mutex<(String, String)>>,
    again: tokio::sync::Mutex<()>,
}
pub struct Made {
    pub rtc: Arc<Rtc>,
    pub answer: String,
    pub found: mpsc::UnboundedReceiver<Option<String>>,
    pub channel: mpsc::Receiver<Channel>,
}

fn credentials() -> (String, String) {
    (random(8), random(16))
}
fn parse_ip(addr: &str) -> Option<IpAddr> {
    addr.split('%').next()?.parse().ok()
}
fn is_local_name(addr: &str) -> bool {
    let b = addr.trim_end_matches('.').as_bytes();
    b.len() > 6 && b[b.len() - 6..].eq_ignore_ascii_case(b".local")
}
/// The address and the kind of a candidate.
fn place(candidate: &str) -> Option<(SocketAddr, &str)> {
    let w: Vec<&str> = candidate.trim_start_matches("a=").split_whitespace().collect();
    Some((SocketAddr::new(parse_ip(w.get(4)?)?, w.get(5)?.parse().ok()?), w.get(7)?))
}
fn classify(own_addr: &str, own_typ: RTCIceCandidateType, other_addr: &str, other_port: u16, other_typ: RTCIceCandidateType, relays: &HashSet<SocketAddr>) -> Option<Route> {
    if own_typ == RTCIceCandidateType::Relay || other_typ == RTCIceCandidateType::Relay {
        return Some(Route::Relay);
    }
    if is_local_name(other_addr) || is_local_name(own_addr) {
        return Some(Route::Lan);
    }
    let (a, b) = (parse_ip(own_addr)?, parse_ip(other_addr)?);
    if relays.contains(&SocketAddr::new(b, other_port)) {
        return Some(Route::Relay);
    }
    Some(if near(a, b) { Route::Lan } else { Route::Direct })
}
/// Whether two computers are in one network.
fn near(own: IpAddr, other: IpAddr) -> bool {
    match (own, other) {
        (IpAddr::V4(a), IpAddr::V4(b)) => a == b || b.is_private() || b.is_link_local() || b.is_loopback(),
        (IpAddr::V6(a), IpAddr::V6(b)) => b.is_loopback() || b.is_unicast_link_local() || b.is_unique_local() || a.segments()[..4] == b.segments()[..4],
        _ => false,
    }
}

impl Rtc {
    /// The certificate of the other side has to be the one of the offer. The library compares them.
    pub async fn answer(offer: String, stun: Vec<String>) -> Result<Made> {
        let ((found_to, found), (gathered_to, gathered), (channel_to, channel)) = (mpsc::unbounded_channel(), watch::channel(false), mpsc::channel(1));
        let servers = if stun.is_empty() { Vec::new() } else { vec![RTCIceServer { urls: stun, ..Default::default() }] };
        let next = Arc::new(Mutex::new(credentials()));
        let given = next.clone();
        let setting = SettingEngineBuilder::new().with_multicast_dns_mode(MulticastDnsMode::QueryOnly).with_ice_restart_credentials(move || given.lock().unwrap().clone());
        let pc = PeerConnectionBuilder::new()
            .with_configuration(RTCConfigurationBuilder::new().with_ice_servers(servers).build())
            .with_handler(Arc::new(Handler { found: found_to, gathered: gathered_to, channel: channel_to }))
            .with_data_channel_send_buffer_limit(WAITS)
            .with_setting_engine(setting.build())
            .with_udp_addrs(vec!["0.0.0.0:0".to_string(), "[::]:0".to_string()])
            .build()
            .await?;
        let rtc = Rtc { pc: Arc::new(pc), gathered, relays: Mutex::default(), next, again: Default::default() };
        rtc.note(&offer);
        let made = async {
            rtc.pc.set_remote_description(RTCSessionDescription::offer(offer)?).await?;
            let answer = rtc.pc.create_answer(None).await?;
            let sdp = answer.sdp.clone();
            rtc.pc.set_local_description(answer).await?;
            Ok(sdp)
        }
        .await;
        match made {
            Ok(answer) => Ok(Made { rtc: Arc::new(rtc), answer, found, channel }),
            Err(e) => {
                rtc.close().await;
                Err(e)
            }
        }
    }
    fn note(&self, lines: &str) {
        let mut relays = self.relays.lock().unwrap();
        relays.extend(lines.lines().filter(|l| l.contains("candidate:")).filter_map(place).filter(|(_, kind)| *kind == "relay").map(|(a, _)| a));
    }
    pub async fn add(&self, candidate: String) -> Result<()> {
        self.note(&candidate);
        self.pc.add_ice_candidate(RTCIceCandidateInit { candidate, sdp_mid: Some("0".into()), sdp_mline_index: Some(0), ..Default::default() }).await
    }
    /// The answer to an offer that looks for the ways again, for a new credential or a new network.
    /// Taking the offer drops the way of now at once, so the answer has to be at the device before `restart`.
    /// The ways to this computer are the same, as the sockets stay.
    pub async fn answer_again(&self) -> Option<String> {
        let _ = tokio::time::timeout(GATHER, self.gathered.clone().wait_for(|done| *done)).await;
        let now = self.pc.local_description().await?.sdp;
        let (name, word) = self.next.lock().unwrap().clone();
        let line = |l: &str| match l.split(':').next() {
            Some("a=ice-ufrag") => format!("a=ice-ufrag:{name}\r\n"),
            Some("a=ice-pwd") => format!("a=ice-pwd:{word}\r\n"),
            _ => format!("{l}\r\n"),
        };
        Some(now.lines().map(line).collect())
    }
    pub async fn restart(&self, offer: String) -> Result<()> {
        let _one = self.again.lock().await;
        self.note(&offer);
        self.pc.set_remote_description(RTCSessionDescription::offer(offer)?).await?;
        let answer = self.pc.create_answer(None).await?;
        self.pc.set_local_description(answer).await?;
        *self.next.lock().unwrap() = credentials();
        Ok(())
    }
    /// The way that the line takes now.
    pub async fn route(&self) -> Option<Route> {
        // The statistics leave out the address of a browser that does not tell it.
        let pair = self.pc.sctp().await?.transport().ice_transport().get_selected_candidate_pair().await.ok()??;
        let (own, other) = (pair.local(), pair.remote());
        let relays = self.relays.lock().unwrap();
        classify(&own.address, own.typ, &other.address, other.port, other.typ, &relays)
    }
    pub async fn close(&self) {
        let _ = self.pc.close().await;
    }
}

/// The two directions of the channel.
pub struct From(pub Channel);
pub struct To(pub Channel);
impl line::From for From {
    async fn next(&mut self) -> Option<Vec<u8>> {
        loop {
            match self.0.poll().await? {
                DataChannelEvent::OnMessage(m) if !m.is_string && m.data.len() <= HEAD + PART => return Some(m.data.to_vec()),
                DataChannelEvent::OnMessage(_) | DataChannelEvent::OnClose => return None,
                _ => {}
            }
        }
    }
}
impl line::To for To {
    async fn room(&mut self, live: bool) -> bool {
        while live {
            match self.0.outstanding_bytes().await {
                Ok(n) if n as usize > WAITS_LIVE => tokio::time::sleep(Duration::from_millis(2)).await,
                Ok(_) => break,
                Err(_) => return false,
            }
        }
        true
    }
    /// Waits while there is too much on its way.
    async fn send(&mut self, bytes: Vec<u8>) -> bool {
        self.0.send(BytesMut::from(&bytes[..])).await.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_networks_of_candidates() {
        let (a, kind) = place("candidate:1 1 udp 41885439 104.30.1.2 50000 typ relay raddr 0.0.0.0 rport 0").unwrap();
        assert!(a.to_string() == "104.30.1.2:50000" && kind == "relay");
        assert!(place("candidate:1 1 udp 1 abc.local 50000 typ host").is_none() && place("").is_none());
        let near = |a: &str, b: &str| near(a.parse().unwrap(), b.parse().unwrap());
        assert!(near("192.168.1.2", "192.168.1.9") && near("240f::1:2:3:4", "240f::9:9:9:9") && near("fe80::1", "fe80::2"));
        assert!(!near("192.168.1.2", "104.30.1.2") && !near("240f:1::1", "240f:2::1") && !near("192.168.1.2", "240f::1"));
    }
    #[test]
    fn route_classification_handles_mdns_ipv6_zone_and_relays() {
        let empty = HashSet::new();
        assert_eq!(classify("192.168.1.2", RTCIceCandidateType::Host, "abc.local", 50000, RTCIceCandidateType::Host, &empty), Some(Route::Lan));
        assert_eq!(classify("192.168.1.2", RTCIceCandidateType::Host, "ABC.LOCAL.", 50000, RTCIceCandidateType::Host, &empty), Some(Route::Lan));
        assert_eq!(classify("fe80::1%en0", RTCIceCandidateType::Host, "fe80::2%en0", 50000, RTCIceCandidateType::Host, &empty), Some(Route::Lan));
        assert_eq!(classify("192.168.1.2", RTCIceCandidateType::Host, "104.30.1.2", 50000, RTCIceCandidateType::Srflx, &empty), Some(Route::Direct));
        assert_eq!(classify("192.168.1.2", RTCIceCandidateType::Relay, "104.30.1.2", 50000, RTCIceCandidateType::Host, &empty), Some(Route::Relay));
        assert_eq!(classify("192.168.1.2", RTCIceCandidateType::Host, "104.30.1.2", 50000, RTCIceCandidateType::Relay, &empty), Some(Route::Relay));
        let relays: HashSet<SocketAddr> = ["104.30.1.2:50000".parse().unwrap()].into_iter().collect();
        assert_eq!(classify("192.168.1.2", RTCIceCandidateType::Host, "104.30.1.2", 50000, RTCIceCandidateType::Prflx, &relays), Some(Route::Relay));
    }
}
