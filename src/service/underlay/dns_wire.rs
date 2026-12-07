//! Shared DNS question and response validation for owned bootstrap sockets.
use hickory_proto::{
    op::{Header, Message, MessageType, OpCode, Query, ResponseCode},
    rr::{DNSClass, Name, RData, RecordType},
    serialize::binary::{BinDecodable, BinDecoder},
};
use std::{io, net::IpAddr};
pub(super) const MAX_MESSAGE: usize = 16384;
pub(super) const MAX_RECORDS: usize = 128;
pub(super) const MAX_ADDRESSES: usize = 32;
pub(super) const MAX_ALIASES: usize = 8;

fn failure(message: &'static str) -> io::Error {
    io::Error::other(message)
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
pub(super) fn hostname(host: &str) -> io::Result<Name> {
    let bare = host.strip_suffix('.').unwrap_or(host);
    if bare.is_empty()
        || bare.len() > 253
        || !bare.is_ascii()
        || bare.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return Err(invalid("Invalid bootstrap DNS hostname"));
    }
    let mut name = Name::from_ascii(bare).map_err(|_| invalid("Invalid bootstrap DNS hostname"))?;
    name.set_fqdn(true);
    Ok(name)
}

pub(super) fn make_query(name: Name, kind: RecordType, id: u16) -> Message {
    let mut message = Message::new(id, MessageType::Query, OpCode::Query);
    message.metadata.recursion_desired = true;
    message.queries.push(Query::query(name, kind));
    message
}

pub(super) enum Answer {
    Addresses(Vec<IpAddr>),
    Alias(Name),
    Empty,
    Truncated,
}

pub(super) fn parse_answer(wire: &[u8], query: &Message) -> io::Result<Answer> {
    if !(12..=MAX_MESSAGE).contains(&wire.len()) || query.queries.len() != 1 {
        return Err(invalid("Invalid DNS message size or query"));
    }
    let mut decoder = BinDecoder::new(wire);
    let header = Header::read(&mut decoder).map_err(|_| invalid("Invalid DNS header"))?;
    if header.metadata.id != query.metadata.id
        || header.metadata.message_type != MessageType::Response
        || header.metadata.op_code != OpCode::Query
        || header.counts.queries != 1
    {
        return Err(invalid("DNS response does not match transaction"));
    }
    let question = Query::read(&mut decoder).map_err(|_| invalid("Invalid DNS question"))?;
    if question != query.queries[0]
        || question.query_class != DNSClass::IN
        || !matches!(question.query_type, RecordType::A | RecordType::AAAA)
    {
        return Err(invalid("DNS response does not match question"));
    }
    // Truncated datagrams may end inside an RR. Validate the transaction and
    // complete question first, then retry this same query over protected TCP.
    if header.metadata.truncation {
        return Ok(Answer::Truncated);
    }
    let records = usize::from(header.counts.answers)
        + usize::from(header.counts.authorities)
        + usize::from(header.counts.additionals);
    if records > MAX_RECORDS {
        return Err(invalid("DNS record count exceeds limit"));
    }
    let mut decoder = BinDecoder::new(wire);
    let message = Message::read(&mut decoder).map_err(|_| invalid("Invalid DNS message"))?;
    if !decoder.is_empty() {
        return Err(invalid("Trailing bytes in DNS message"));
    }
    match message.metadata.response_code {
        ResponseCode::NXDomain => return Ok(Answer::Empty),
        ResponseCode::NoError => {}
        _ => return Err(failure("Underlay DNS server returned an error")),
    }
    let mut current = question.name.clone();
    let mut visited = Vec::new();
    for _ in 0..=MAX_ALIASES {
        if visited.contains(&current) {
            return Err(invalid("DNS alias cycle"));
        }
        visited.push(current.clone());
        let mut target = None;
        let mut addresses = Vec::new();
        for record in &message.answers {
            if record.name != current || record.dns_class != DNSClass::IN {
                continue;
            }
            match &record.data {
                RData::CNAME(alias) => {
                    if target.as_ref().is_some_and(|name| name != &alias.0) {
                        return Err(invalid("Conflicting DNS aliases"));
                    }
                    target = Some(alias.0.clone());
                }
                RData::A(address) if question.query_type == RecordType::A => {
                    addresses.push(IpAddr::V4(address.0))
                }
                RData::AAAA(address) if question.query_type == RecordType::AAAA => {
                    addresses.push(IpAddr::V6(address.0))
                }
                _ => {}
            }
            if addresses.len() > MAX_ADDRESSES {
                return Err(invalid("DNS address limit exceeded"));
            }
        }
        if !addresses.is_empty() {
            if target.is_some() {
                return Err(invalid("DNS name has both alias and address data"));
            }
            return Ok(Answer::Addresses(addresses));
        }
        match target {
            Some(target) => current = target,
            None if current != question.name => return Ok(Answer::Alias(current)),
            None => return Ok(Answer::Empty),
        }
    }
    Err(invalid("DNS alias limit exceeded"))
}

pub(super) async fn answer_with_tcp<F>(
    query: &Message,
    udp: &[u8],
    tcp: impl FnOnce() -> F,
) -> io::Result<Answer>
where
    F: std::future::Future<Output = io::Result<Vec<u8>>>,
{
    match parse_answer(udp, query)? {
        Answer::Truncated => match parse_answer(&tcp().await?, query)? {
            Answer::Truncated => Err(invalid("DNS TCP answer remains truncated")),
            result => Ok(result),
        },
        result => Ok(result),
    }
}
#[cfg(test)]
mod protected_fallback_tests {
    use super::*;
    use std::cell::Cell;
    #[tokio::test]
    async fn exact_question_controls_tcp_and_stale_tcp_results_are_rejected() {
        let query = make_query(hostname("bootstrap.example").unwrap(), RecordType::A, 13);
        let mut reply = Message::response(13, OpCode::Query);
        reply.queries = query.queries.clone();
        let good = reply.to_vec().unwrap();
        let used = Cell::new(0);
        let terminal = answer_with_tcp(&query, &good, || async {
            panic!("ordinary response retried")
        })
        .await
        .unwrap();
        assert!(matches!(terminal, Answer::Empty));
        reply.metadata.truncation = true;
        let truncated = reply.to_vec().unwrap();
        let terminal = answer_with_tcp(&query, &truncated, || async {
            used.set(used.get() + 1);
            Ok(good.clone())
        })
        .await
        .unwrap();
        assert_eq!(used.get(), 1);
        assert!(matches!(terminal, Answer::Empty));
        reply.metadata.id = 14;
        let wrong = reply.to_vec().unwrap();
        assert!(
            answer_with_tcp(&query, &wrong, || async { panic!("foreign UDP retried") })
                .await
                .is_err()
        );
        assert!(
            answer_with_tcp(&query, &truncated, || async { Ok(wrong) })
                .await
                .is_err()
        );
    }
}
