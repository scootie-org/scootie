// The remote probe is resolver-first; any well-formed DNS answer, or an open
// fallback port, proves that bytes made the round trip.
use super::*;
use crate::health::probe::dns::GOLDEN_A_RESPONSE;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::net::TcpListener;
use std::rc::Rc;
use std::thread;

type Responder = Box<dyn FnMut(&[u8]) -> Vec<Vec<u8>>>;

/// Rewrites a golden response's transaction id to the query's.
fn with_id(packet: &[u8], query: &[u8]) -> Vec<u8> {
    let mut p = packet.to_vec();
    p[0] = query[0];
    p[1] = query[1];
    p
}

fn golden(packet: &'static [u8]) -> Responder {
    Box::new(move |query| vec![with_id(packet, query)])
}

fn silent() -> Responder {
    Box::new(|_: &[u8]| Vec::new())
}

struct FakeSock {
    responder: Responder,
    queued: Vec<Vec<u8>>,
    pos: usize,
}

impl Datagram for FakeSock {
    fn send(&mut self, payload: &[u8]) -> io::Result<()> {
        self.queued = (self.responder)(payload);
        Ok(())
    }

    fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.queued.get(self.pos) {
            Some(packet) => {
                let n = packet.len().min(buf.len());
                buf[..n].copy_from_slice(&packet[..n]);
                self.pos += 1;
                Ok(n)
            }
            // The real socket's read timeout; the probe must stop here.
            None => Err(io::Error::new(io::ErrorKind::TimedOut, "timed out")),
        }
    }
}

#[derive(Default)]
struct FakeNet {
    responders: HashMap<String, Responder>,
    udp_errors: HashMap<String, io::ErrorKind>,
    tcp_ok: HashSet<String>,
    udp_addrs: Vec<String>,
    tcp_addrs: Vec<String>,
    ifaces: Vec<String>,
}

impl FakeNet {
    fn on_udp(&mut self, addr: &str, responder: Responder) {
        self.responders.insert(addr.to_string(), responder);
    }

    fn udp_error(&mut self, addr: &str, kind: io::ErrorKind) {
        self.udp_errors.insert(addr.to_string(), kind);
    }

    fn tcp_ok(&mut self, addr: &str) {
        self.tcp_ok.insert(addr.to_string());
    }
}

struct Shared(Rc<RefCell<FakeNet>>);

impl Net for Shared {
    fn udp(
        &mut self,
        addr: &str,
        iface: &str,
        _timeout: Duration,
    ) -> io::Result<Box<dyn Datagram>> {
        let mut net = self.0.borrow_mut();
        net.udp_addrs.push(addr.to_string());
        net.ifaces.push(iface.to_string());
        if let Some(kind) = net.udp_errors.get(addr) {
            return Err(io::Error::new(*kind, "dial failed"));
        }
        match net.responders.remove(addr) {
            Some(responder) => Ok(Box::new(FakeSock {
                responder,
                queued: Vec::new(),
                pos: 0,
            })),
            None => Err(io::Error::new(io::ErrorKind::ConnectionRefused, "refused")),
        }
    }

    fn tcp(&mut self, addr: &str, _iface: &str, _timeout: Duration) -> io::Result<()> {
        let mut net = self.0.borrow_mut();
        net.tcp_addrs.push(addr.to_string());
        if net.tcp_ok.contains(addr) {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::ConnectionRefused, "refused"))
        }
    }
}

fn prober(targets: &[&str], iface: &str) -> (Prober, Rc<RefCell<FakeNet>>) {
    let fake = Rc::new(RefCell::new(FakeNet::default()));
    let p = Prober::with_net(
        Box::new(Shared(fake.clone())),
        targets.iter().map(|t| t.to_string()).collect(),
        iface,
    );
    (p, fake)
}

fn resolvers(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

// ---------------------------------------------------------- permissive A

#[test]
fn probe_resolver_answer_short_circuits_the_tcp_targets() {
    let (mut p, fake) = prober(&["8.8.8.8:53"], "");
    fake.borrow_mut()
        .on_udp("1.1.1.1:53", golden(&GOLDEN_A_RESPONSE));
    let out = p.probe(&resolvers(&["1.1.1.1"]));
    assert!(out.reachable);
    assert_eq!(out.detail, "dns 1.1.1.1:53 answered");
    assert!(fake.borrow().tcp_addrs.is_empty());
}

#[test]
fn probe_adds_the_default_dns_port_and_binds_the_interface() {
    let (mut p, fake) = prober(&["8.8.8.8:53"], "wwan0");
    fake.borrow_mut()
        .on_udp("1.1.1.1:53", golden(&GOLDEN_A_RESPONSE));
    let out = p.probe(&resolvers(&["1.1.1.1"]));
    assert!(out.reachable);
    let net = fake.borrow();
    assert_eq!(net.udp_addrs, vec!["1.1.1.1:53".to_string()]);
    assert_eq!(net.ifaces, vec!["wwan0".to_string()]);
}

#[test]
fn probe_ignores_short_wrong_id_and_non_response_packets_until_deadline() {
    let (mut p, fake) = prober(&["8.8.8.8:53"], "");
    fake.borrow_mut().on_udp(
        "1.1.1.1:53",
        Box::new(|query: &[u8]| {
            let mut wrong = with_id(&GOLDEN_A_RESPONSE, query);
            wrong[0] ^= 0xff;
            let mut not_response = with_id(&GOLDEN_A_RESPONSE, query);
            not_response[2] &= 0x7f;
            vec![
                vec![0u8; 3], // short
                wrong,        // stale/spoofed id
                not_response, // QR clear
                with_id(&GOLDEN_A_RESPONSE, query),
            ]
        }),
    );
    let out = p.probe(&resolvers(&["1.1.1.1"]));
    assert!(out.reachable, "detail: {}", out.detail);
    assert_eq!(out.detail, "dns 1.1.1.1:53 answered");
}

#[test]
fn probe_ignores_silence_until_the_deadline() {
    let (mut p, fake) = prober(&["8.8.8.8:53"], "");
    fake.borrow_mut().on_udp("1.1.1.1:53", silent());
    let out = p.probe(&resolvers(&["1.1.1.1"]));
    assert!(!out.reachable);
    assert_eq!(
        out.detail,
        "no target answered: dns 1.1.1.1:53: timed out; tcp 8.8.8.8:53: refused"
    );
}

#[test]
fn probe_ignores_a_short_packet_until_the_deadline() {
    let (mut p, fake) = prober(&["8.8.8.8:53"], "");
    fake.borrow_mut()
        .on_udp("1.1.1.1:53", Box::new(|_: &[u8]| vec![vec![1, 2, 3]]));
    let out = p.probe(&resolvers(&["1.1.1.1"]));
    assert!(!out.reachable);
    assert!(
        out.detail
            .starts_with("no target answered: dns 1.1.1.1:53: timed out"),
        "detail: {}",
        out.detail
    );
}

#[test]
fn probe_accepts_any_rcode_in_the_permissive_query() {
    let (mut p, fake) = prober(&["8.8.8.8:53"], "");
    fake.borrow_mut().on_udp(
        "1.1.1.1:53",
        Box::new(|query: &[u8]| {
            let mut nxdomain = with_id(&GOLDEN_A_RESPONSE, query);
            nxdomain[3] = 0x83; // NXDOMAIN
            vec![nxdomain]
        }),
    );
    let out = p.probe(&resolvers(&["1.1.1.1"]));
    assert!(out.reachable);
    assert_eq!(out.detail, "dns 1.1.1.1:53 answered");
}

#[test]
fn probe_falls_back_to_a_tcp_target_when_the_resolver_fails() {
    let (mut p, fake) = prober(&["8.8.8.8:53"], "");
    fake.borrow_mut().tcp_ok("8.8.8.8:53");
    let out = p.probe(&resolvers(&["1.1.1.1"]));
    assert_eq!(out.detail, "tcp 8.8.8.8:53 open");
    assert_eq!(fake.borrow().tcp_addrs, vec!["8.8.8.8:53".to_string()]);
}

#[test]
fn probe_joins_every_failed_attempt_into_the_detail() {
    let (mut p, fake) = prober(&["8.8.8.8:53"], "");
    fake.borrow_mut()
        .udp_error("1.1.1.1:53", io::ErrorKind::ConnectionRefused);
    let out = p.probe(&resolvers(&["1.1.1.1"]));
    assert!(!out.reachable);
    assert_eq!(
        out.detail,
        "no target answered: dns 1.1.1.1:53: dial failed; tcp 8.8.8.8:53: refused"
    );
}

#[test]
fn probe_uses_the_default_targets_when_none_are_configured() {
    let (mut p, _fake) = prober(&[], "");
    let out = p.probe(&[]);
    assert!(!out.reachable);
    assert_eq!(
        out.detail,
        "no target answered: tcp 8.8.8.8:53: refused; tcp 1.1.1.1:53: refused; \
             tcp 9.9.9.9:53: refused; tcp 208.67.222.222:53: refused"
    );
}

// ------------------------------------------------------------ real net

#[test]
fn prober_new_wires_the_real_socket_seam() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    drop(listener);
    let mut p = Prober::new(vec![addr.clone()], "");
    let out = p.probe(&[]);
    assert!(!out.reachable);
    assert!(
        out.detail
            .starts_with(&format!("no target answered: tcp {addr}: ")),
        "detail: {}",
        out.detail
    );
    // The OS error text is not deterministic: the ephemeral port can be
    // re-bound by a concurrent test between the drop above and the dial.
    // The wiring assertion is that the real seam dialled this exact target
    // and reported the failure, not which errno the kernel chose.
    assert!(out.detail.len() > format!("no target answered: tcp {addr}: ").len());
}

#[test]
fn real_net_udp_round_trips_on_loopback() {
    let server = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap().to_string();
    let t = thread::spawn(move || {
        let mut buf = [0u8; 16];
        let (n, peer) = server.recv_from(&mut buf).unwrap();
        server.send_to(&buf[..n], peer).unwrap();
    });
    let mut net = RealNet;
    let mut sock = net.udp(&addr, "", Duration::from_secs(2)).unwrap();
    sock.send(b"probe").unwrap();
    let mut buf = [0u8; 16];
    let n = sock.recv(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"probe");
    t.join().unwrap();
}

#[test]
fn real_net_tcp_dials_an_open_port() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let t = thread::spawn(move || {
        let _ = listener.accept();
    });
    let mut net = RealNet;
    assert!(net.tcp(&addr, "", Duration::from_secs(2)).is_ok());
    t.join().unwrap();
}

#[test]
fn real_net_reports_a_refused_tcp_dial() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    drop(listener);
    let mut net = RealNet;
    assert!(net.tcp(&addr, "", Duration::from_millis(500)).is_err());
}

#[test]
fn real_net_rejects_an_unparseable_address() {
    let mut net = RealNet;
    assert!(net
        .tcp("not an address", "", Duration::from_millis(10))
        .is_err());
    assert!(net
        .udp("not an address", "", Duration::from_millis(10))
        .is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn real_net_rejects_an_unusable_bind_device() {
    let mut net = RealNet;
    assert!(net
        .udp("127.0.0.1:53", "ww\u{0}an", Duration::from_millis(10))
        .is_err());
    assert!(net
        .udp(
            "127.0.0.1:53",
            "scootie-probe-missing0",
            Duration::from_millis(10)
        )
        .is_err());
    assert!(net
        .tcp("127.0.0.1:53", "ww\u{0}an", Duration::from_millis(10))
        .is_err());
    assert!(net
        .tcp(
            "127.0.0.1:53",
            "scootie-probe-missing0",
            Duration::from_millis(10)
        )
        .is_err());
}
