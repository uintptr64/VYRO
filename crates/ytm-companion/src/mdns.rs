//! mDNS advertisement and query responder for `_ytmdesktop._tcp.local` (spec §13.7,
//! F276/F277).
//!
//! Advertised while the server is enabled:
//!
//! * service type `_ytmdesktop._tcp.local`;
//! * instance `"<hostname>._ytmdesktop._tcp.local"`, target `"<hostname>.local"`;
//! * SRV port 9863 (or the configured port), weight 0, priority 0;
//! * an empty TXT record;
//! * one `A` record per non-loopback IPv4 address of every interface, TTL 60.
//!
//! Answers (TTLs as the original):
//!
//! | question | answer | additionals |
//! | --- | --- | --- |
//! | `_services._dns-sd._udp.local` (any type) | PTR to `_ytmdesktop._tcp.local`, TTL 3960 | — |
//! | `_ytmdesktop._tcp.local` PTR | PTR to the instance, TTL 60 | SRV/TXT TTL 60 + A records |
//! | instance SRV | SRV, TTL 120 | A records |
//! | instance TXT | TXT, TTL 120 | A records |
//! | `<hostname>.local` A/AAAA | every A record, TTL 60 | — |
//!
//! The advertisement is best effort: if the multicast socket cannot be bound (no
//! network, port taken by an unusual setup) the HTTP/IPC server still runs and only
//! discovery is missing. The original never handled that failure; doing so here keeps
//! `enable` from failing for a non-essential feature.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;

use crate::config::MDNS_SERVICE_TYPE;

const DNS_SD_SERVICE_TYPE: &str = "_services._dns-sd._udp.local";
const MDNS_MULTICAST: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;
const TYPE_A: u16 = 1;
const TYPE_PTR: u16 = 12;
const TYPE_TXT: u16 = 16;
const TYPE_AAAA: u16 = 28;
const TYPE_SRV: u16 = 33;
const CLASS_IN: u16 = 1;
const TTL_A: u32 = 60;
const TTL_SERVICE_PTR: u32 = 60;
const TTL_INSTANCE: u32 = 120;
const TTL_ENUMERATION: u32 = 3960;

/// The records this host advertises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Records {
    /// Host name without the `.local` domain and without any domain suffix.
    pub hostname: String,
    /// Port advertised in the SRV record.
    pub port: u16,
    /// One `A` record per non-loopback IPv4 address.
    pub addresses: Vec<Ipv4Addr>,
}

impl Records {
    /// Builds the record set for `hostname` (a bare host name is expected).
    pub fn new(hostname: &str, port: u16, addresses: Vec<Ipv4Addr>) -> Self {
        Self { hostname: hostname.to_string(), port, addresses }
    }

    /// The instance name, `"<hostname>._ytmdesktop._tcp.local"`.
    pub fn instance_name(&self) -> String {
        format!("{}.{}", self.hostname, MDNS_SERVICE_TYPE)
    }

    /// The SRV target, `"<hostname>.local"`.
    pub fn host_name(&self) -> String {
        format!("{}.local", self.hostname)
    }

    /// Collects the host name and IPv4 addresses of this machine.
    pub fn from_system(port: u16) -> Self {
        let hostname = hostname::get()
            .ok()
            .and_then(|name| name.into_string().ok())
            .map(|name| name.split('.').next().unwrap_or("").to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "vyro".to_string());
        Self::new(&hostname, port, interface_addresses())
    }
}

/// Every non-loopback IPv4 address of every interface, in interface order.
pub fn interface_addresses() -> Vec<Ipv4Addr> {
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let mut addresses = Vec::new();
    for interface in interfaces {
        if let if_addrs::IfAddr::V4(v4) = interface.addr
            && !v4.ip.is_loopback()
            && !addresses.contains(&v4.ip)
        {
            addresses.push(v4.ip);
        }
    }
    addresses
}

/// A parsed DNS question.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Question {
    name: String,
    qtype: u16,
}

/// Builds a one-question DNS query packet (tests use it to drive [`responses_for_query`]).
#[cfg(test)]
pub(crate) fn query_packet(id: u16, name: &str, qtype: u16) -> Vec<u8> {
    let mut packet = Vec::new();
    packet.extend_from_slice(&id.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes()); // flags: standard query
    packet.extend_from_slice(&1u16.to_be_bytes()); // qdcount
    packet.extend_from_slice(&0u16.to_be_bytes()); // ancount
    packet.extend_from_slice(&0u16.to_be_bytes()); // nscount
    packet.extend_from_slice(&0u16.to_be_bytes()); // arcount
    encode_name(name, &mut packet);
    packet.extend_from_slice(&qtype.to_be_bytes());
    packet.extend_from_slice(&CLASS_IN.to_be_bytes());
    packet
}

/// Builds one DNS response packet per matched question, "as the original did"
/// (it answered each question with its own response packet).
pub fn responses_for_query(query: &[u8], records: &Records) -> Vec<Vec<u8>> {
    let Some((id, questions)) = parse_query(query) else {
        return Vec::new();
    };
    let mut responses = Vec::new();
    for question in questions {
        if let Some((answers, additionals)) = answer(&question, records) {
            responses.push(encode_response(id, &answers, &additionals));
        }
    }
    responses
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RData {
    Ptr(String),
    Srv { port: u16, target: String },
    Txt,
    A(Ipv4Addr),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    name: String,
    rtype: u16,
    ttl: u32,
    data: RData,
}

fn answer(question: &Question, records: &Records) -> Option<(Vec<Record>, Vec<Record>)> {
    let name = question.name.to_lowercase();
    let service_type = MDNS_SERVICE_TYPE.to_lowercase();
    let instance = records.instance_name();
    let instance_lower = instance.to_lowercase();
    let host = records.host_name();
    let host_lower = host.to_lowercase();

    let a_records: Vec<Record> = records
        .addresses
        .iter()
        .map(|address| Record {
            name: host.clone(),
            rtype: TYPE_A,
            ttl: TTL_A,
            data: RData::A(*address),
        })
        .collect();

    if name == DNS_SD_SERVICE_TYPE {
        return Some((
            vec![Record {
                name: DNS_SD_SERVICE_TYPE.to_string(),
                rtype: TYPE_PTR,
                ttl: TTL_ENUMERATION,
                data: RData::Ptr(MDNS_SERVICE_TYPE.to_string()),
            }],
            Vec::new(),
        ));
    }

    if name == service_type && question.qtype == TYPE_PTR {
        let mut additionals = vec![
            Record {
                name: instance.clone(),
                rtype: TYPE_SRV,
                ttl: TTL_SERVICE_PTR,
                data: RData::Srv { port: records.port, target: host.clone() },
            },
            Record {
                name: instance.clone(),
                rtype: TYPE_TXT,
                ttl: TTL_SERVICE_PTR,
                data: RData::Txt,
            },
        ];
        additionals.extend(a_records);
        return Some((
            vec![Record {
                name: MDNS_SERVICE_TYPE.to_string(),
                rtype: TYPE_PTR,
                ttl: TTL_SERVICE_PTR,
                data: RData::Ptr(instance),
            }],
            additionals,
        ));
    }

    if name == instance_lower {
        let mut answers = Vec::new();
        if question.qtype == TYPE_SRV {
            answers.push(Record {
                name: instance.clone(),
                rtype: TYPE_SRV,
                ttl: TTL_INSTANCE,
                data: RData::Srv { port: records.port, target: host.clone() },
            });
        }
        if question.qtype == TYPE_TXT {
            answers.push(Record {
                name: instance.clone(),
                rtype: TYPE_TXT,
                ttl: TTL_INSTANCE,
                data: RData::Txt,
            });
        }
        if answers.is_empty() {
            return None;
        }
        return Some((answers, a_records));
    }

    if name == host_lower && (question.qtype == TYPE_A || question.qtype == TYPE_AAAA) {
        if a_records.is_empty() {
            return None;
        }
        return Some((a_records, Vec::new()));
    }

    None
}

fn parse_query(query: &[u8]) -> Option<(u16, Vec<Question>)> {
    if query.len() < 12 {
        return None;
    }
    let id = u16::from_be_bytes([query[0], query[1]]);
    let qdcount = u16::from_be_bytes([query[4], query[5]]) as usize;
    let mut offset = 12;
    let mut questions = Vec::with_capacity(qdcount);
    for _ in 0..qdcount {
        let (name, next) = read_name(query, offset)?;
        offset = next;
        if offset + 4 > query.len() {
            return None;
        }
        let qtype = u16::from_be_bytes([query[offset], query[offset + 1]]);
        offset += 4; // type + class
        questions.push(Question { name, qtype });
    }
    Some((id, questions))
}

fn read_name(packet: &[u8], start: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut offset = start;
    let mut jumps = 0;
    let mut next_offset = None;
    loop {
        let length = *packet.get(offset)?;
        if length == 0 {
            offset += 1;
            break;
        }
        if length & 0xc0 == 0xc0 {
            let low = *packet.get(offset + 1)?;
            let pointer = u16::from_be_bytes([length & 0x3f, low]) as usize;
            if next_offset.is_none() {
                next_offset = Some(offset + 2);
            }
            jumps += 1;
            if jumps > 16 {
                return None;
            }
            offset = pointer;
            continue;
        }
        let length = length as usize;
        let label = packet.get(offset + 1..offset + 1 + length)?;
        labels.push(String::from_utf8_lossy(label).into_owned());
        offset += 1 + length;
    }
    Some((labels.join("."), next_offset.unwrap_or(offset)))
}

fn encode_name(name: &str, out: &mut Vec<u8>) {
    for label in name.split('.').filter(|label| !label.is_empty()) {
        let bytes = label.as_bytes();
        let length = bytes.len().min(63);
        out.push(length as u8);
        out.extend_from_slice(&bytes[..length]);
    }
    out.push(0);
}

fn encode_response(id: u16, answers: &[Record], additionals: &[Record]) -> Vec<u8> {
    let mut packet = Vec::new();
    packet.extend_from_slice(&id.to_be_bytes());
    packet.extend_from_slice(&0x8400u16.to_be_bytes()); // response + authoritative
    packet.extend_from_slice(&0u16.to_be_bytes()); // qdcount
    packet.extend_from_slice(&(answers.len() as u16).to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes()); // nscount
    packet.extend_from_slice(&(additionals.len() as u16).to_be_bytes());
    for record in answers.iter().chain(additionals) {
        encode_record(record, &mut packet);
    }
    packet
}

fn encode_record(record: &Record, out: &mut Vec<u8>) {
    encode_name(&record.name, out);
    out.extend_from_slice(&record.rtype.to_be_bytes());
    out.extend_from_slice(&CLASS_IN.to_be_bytes());
    out.extend_from_slice(&record.ttl.to_be_bytes());
    let mut data = Vec::new();
    match &record.data {
        RData::Ptr(target) => encode_name(target, &mut data),
        RData::Srv { port, target } => {
            data.extend_from_slice(&0u16.to_be_bytes()); // priority
            data.extend_from_slice(&0u16.to_be_bytes()); // weight
            data.extend_from_slice(&port.to_be_bytes());
            encode_name(target, &mut data);
        }
        RData::Txt => {}
        RData::A(address) => data.extend_from_slice(&address.octets()),
    }
    out.extend_from_slice(&(data.len() as u16).to_be_bytes());
    out.extend_from_slice(&data);
}

/// A bound multicast query responder, ready to be polled.
#[derive(Debug)]
pub(crate) struct MdnsSocket {
    socket: tokio::net::UdpSocket,
    records: Arc<Records>,
}

impl MdnsSocket {
    /// Answers multicast queries until the task is aborted.
    pub(crate) async fn serve(self) -> std::io::Result<()> {
        let Self { socket, records } = self;
        let mut buffer = [0u8; 2048];
        loop {
            let (length, source) = socket.recv_from(&mut buffer).await?;
            for response in responses_for_query(&buffer[..length], &records) {
                let _ =
                    socket.send_to(&response, SocketAddrV4::new(MDNS_MULTICAST, MDNS_PORT)).await;
                // Answer the querying host directly too, which is what makes discovery work
                // when multicast loopback is unavailable.
                let _ = socket.send_to(&response, source).await;
            }
        }
    }
}

/// Binds the mDNS multicast socket and joins the advertised interfaces.
///
/// Separated from [`MdnsSocket::serve`] so the lifecycle can report a bind failure
/// through [`crate::CompanionStatus`] instead of only logging it.
pub(crate) async fn bind(records: Arc<Records>) -> std::io::Result<MdnsSocket> {
    let bind_addr: SocketAddr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT).into();
    bind_at(records, bind_addr).await
}

async fn bind_at(records: Arc<Records>, bind_addr: SocketAddr) -> std::io::Result<MdnsSocket> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    {
        // Best effort: several instances (or other mDNS software) may share 5353.
        let _ = socket.set_reuse_port(true);
    }
    socket.set_nonblocking(true)?;
    socket.bind(&bind_addr.into())?;
    for address in &records.addresses {
        // Joining on the interface address catches queries on that network; failures
        // (e.g. an address that vanished) are not fatal.
        let _ = socket.join_multicast_v4(&MDNS_MULTICAST, address);
    }
    let _ = socket.join_multicast_v4(&MDNS_MULTICAST, &Ipv4Addr::UNSPECIFIED);
    let std_socket: std::net::UdpSocket = socket.into();
    let socket = tokio::net::UdpSocket::from_std(std_socket)?;
    Ok(MdnsSocket { socket, records })
}

/// Runs the multicast query responder until the task is aborted.
#[allow(dead_code)]
pub(crate) async fn serve(records: Arc<Records>) -> std::io::Result<()> {
    bind(records).await?.serve().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn records() -> Records {
        Records::new(
            "testbox",
            9863,
            vec![Ipv4Addr::new(192, 168, 1, 20), Ipv4Addr::new(10, 0, 0, 5)],
        )
    }

    fn decode_answers(packet: &[u8]) -> (u16, u16, u16, Vec<(String, u16, u32)>) {
        let id = u16::from_be_bytes([packet[0], packet[1]]);
        let flags = u16::from_be_bytes([packet[2], packet[3]]);
        let ancount = u16::from_be_bytes([packet[6], packet[7]]);
        let arcount = u16::from_be_bytes([packet[10], packet[11]]);
        let mut offset = 12;
        let mut records = Vec::new();
        for _ in 0..(ancount + arcount) {
            let (name, next) = read_name(packet, offset).unwrap();
            offset = next;
            let rtype = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
            let ttl = u32::from_be_bytes([
                packet[offset + 4],
                packet[offset + 5],
                packet[offset + 6],
                packet[offset + 7],
            ]);
            offset += 8;
            let rdlength = u16::from_be_bytes([packet[offset], packet[offset + 1]]) as usize;
            offset += 2 + rdlength;
            records.push((name, rtype, ttl));
        }
        assert_eq!(offset, packet.len());
        (id, flags, ancount, records)
    }

    #[test]
    fn enumeration_query_answers_with_a_long_ttl() {
        let query = query_packet(7, "_services._dns-sd._udp.local", TYPE_PTR);
        let responses = responses_for_query(&query, &records());
        assert_eq!(responses.len(), 1);
        let (id, flags, ancount, answers) = decode_answers(&responses[0]);
        assert_eq!(id, 7);
        assert_eq!(flags, 0x8400);
        assert_eq!(ancount, 1);
        assert_eq!(answers[0].0, "_services._dns-sd._udp.local");
        assert_eq!(answers[0].1, TYPE_PTR);
        assert_eq!(answers[0].2, 3960);
    }

    #[test]
    fn service_type_pointer_ships_srv_txt_and_a_records() {
        let query = query_packet(1, "_ytmdesktop._tcp.local", TYPE_PTR);
        let responses = responses_for_query(&query, &records());
        assert_eq!(responses.len(), 1);
        let (_, _, ancount, answers) = decode_answers(&responses[0]);
        assert_eq!(ancount, 1);
        assert_eq!(answers[0], ("_ytmdesktop._tcp.local".into(), TYPE_PTR, 60));
        let types: Vec<u16> = answers.iter().map(|(_, rtype, _)| *rtype).collect();
        assert_eq!(&types[1..], &[TYPE_SRV, TYPE_TXT, TYPE_A, TYPE_A]);
        assert_eq!(answers[1].2, 60);
        assert_eq!(answers[2].2, 60);
        assert_eq!(answers[3].0, "testbox.local");
        assert_eq!(answers[3].2, 60);
    }

    #[test]
    fn instance_queries_answer_srv_or_txt_with_a_records() {
        let instance = records().instance_name();
        assert_eq!(instance, "testbox._ytmdesktop._tcp.local");
        let srv = responses_for_query(&query_packet(2, &instance, TYPE_SRV), &records());
        let (_, _, _, answers) = decode_answers(&srv[0]);
        assert_eq!(answers[0], (instance.clone(), TYPE_SRV, 120));
        assert_eq!(answers[1].1, TYPE_A);
        assert_eq!(answers.len(), 3);

        let txt = responses_for_query(&query_packet(3, &instance, TYPE_TXT), &records());
        let (_, _, _, answers) = decode_answers(&txt[0]);
        assert_eq!(answers[0], (instance.clone(), TYPE_TXT, 120));

        // A type the original did not answer for the instance yields no response.
        assert!(responses_for_query(&query_packet(4, &instance, TYPE_A), &records()).is_empty());
    }

    #[test]
    fn hostname_queries_answer_all_a_records() {
        let responses = responses_for_query(&query_packet(5, "testbox.local", TYPE_A), &records());
        let (_, _, ancount, answers) = decode_answers(&responses[0]);
        assert_eq!(ancount, 2);
        assert_eq!(answers[0], ("testbox.local".into(), TYPE_A, 60));
        assert_eq!(answers[1], ("testbox.local".into(), TYPE_A, 60));

        let aaaa = responses_for_query(&query_packet(6, "TestBox.local", TYPE_AAAA), &records());
        assert_eq!(decode_answers(&aaaa[0]).3.len(), 2);
    }

    #[test]
    fn unrelated_and_malformed_queries_are_ignored() {
        assert!(
            responses_for_query(&query_packet(8, "other.local", TYPE_A), &records()).is_empty()
        );
        assert!(responses_for_query(&[], &records()).is_empty());
        assert!(responses_for_query(&[0, 1, 2], &records()).is_empty());
        assert!(
            responses_for_query(&query_packet(9, "_ytmdesktop._tcp.local", TYPE_A), &records())
                .is_empty()
        );
        // No addresses: the A question is not answered with an empty record set.
        let empty = Records::new("testbox", 9863, Vec::new());
        assert!(responses_for_query(&query_packet(10, "testbox.local", TYPE_A), &empty).is_empty());
    }

    #[tokio::test]
    async fn bind_failure_is_reported_instead_of_silently_ignored() {
        // A non-local address cannot be bound, so the error path is deterministic
        // even on a host with other mDNS software sharing port 5353.
        let unassignable: SocketAddr = "192.0.2.1:5353".parse().unwrap();
        let error = bind_at(Arc::new(records()), unassignable).await.unwrap_err();
        assert!(!error.to_string().is_empty());
    }

    #[test]
    fn system_records_exclude_loopback() {
        for address in interface_addresses() {
            assert!(!address.is_loopback());
        }
        let system = Records::from_system(9863);
        assert!(!system.hostname.is_empty());
        assert!(!system.hostname.contains('.'));
        assert_eq!(system.instance_name(), format!("{}.{MDNS_SERVICE_TYPE}", system.hostname));
    }
}
