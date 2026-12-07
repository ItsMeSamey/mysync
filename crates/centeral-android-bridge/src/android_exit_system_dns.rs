//! Session-local DNS proxy. The original Android Network owns every resolver query.
use super::android_exit_ipv4::Ipv4ExitPolicy;
use centeral_sdk::device_dns::subnet_tcp::FlowAuthority;
use centeral_sdk::device_dns::{EndpointDns, Error, Ingress};
use std::{collections::BTreeSet, io, net::Ipv4Addr};

const MAX_QUERIES: usize = 16;
const MAX_ANSWER: usize = 8192;

pub(super) enum SystemDnsPoll {
    Pending,
    Unavailable,
    Answer(usize),
}

pub(super) trait PlatformDns: FlowAuthority {
    fn begin_system_dns(&self, token: u64, query: &[u8]) -> io::Result<bool>;
    fn poll_system_dns(&self, token: u64, answer: &mut [u8]) -> io::Result<SystemDnsPoll>;
    fn cancel_system_dns(&self, token: u64);
}

pub(super) struct SystemDns<P: PlatformDns> {
    platform: P,
    endpoint: EndpointDns,
    original: BTreeSet<u64>,
}

impl<P: PlatformDns> SystemDns<P> {
    pub(super) fn new(
        platform: P,
        client: Ipv4Addr,
        endpoint: Ipv4Addr,
        protected: &[Ipv4Addr],
        mtu: u16,
        seed: u64,
    ) -> io::Result<Self> {
        Ok(Self {
            platform,
            endpoint: EndpointDns::new_system_proxy(client, endpoint, protected, mtu, seed, 0)
                .map_err(dns_error)?,
            original: BTreeSet::new(),
        })
    }

    /// The packet already passed the exact live exit policy. On local congestion,
    /// an unaccepted DNS datagram is lost; TCP peers retransmit unacknowledged data.
    pub(super) fn ingest(&mut self, packet: &[u8], tick: u64) -> io::Result<()> {
        match self.endpoint.ingest(packet, tick).map_err(dns_error)? {
            Ingress::Consumed | Ingress::Backpressure => Ok(()),
            Ingress::NotDns => Err(io::Error::other("wrong system DNS ingress endpoint")),
        }
    }

    pub(super) fn step(
        &mut self,
        policy: &Ipv4ExitPolicy,
        unix: u64,
        tick: u64,
        budget: usize,
        mut publish: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        policy.check_system_dns_live(unix)?;
        self.platform.current(|| Ok(()))?;
        let mut bytes = [0; MAX_ANSWER];
        for token in self.original.iter().copied().collect::<Vec<_>>() {
            if !self
                .endpoint
                .query_pending(token, tick)
                .map_err(dns_error)?
            {
                self.platform.cancel_system_dns(token);
                self.original.remove(&token);
                continue;
            }
            let result = self
                .platform
                .current(|| self.platform.poll_system_dns(token, &mut bytes))?;
            match result {
                SystemDnsPoll::Pending => continue,
                SystemDnsPoll::Unavailable => {
                    self.endpoint.fail(token, tick).map_err(dns_error)?;
                }
                SystemDnsPoll::Answer(count) => {
                    let answer = bytes
                        .get(..count)
                        .ok_or_else(|| io::Error::other("system DNS answer length"))?;
                    self.platform.current(|| Ok(()))?;
                    match self.endpoint.answer(token, answer, tick) {
                        Ok(_) => {}
                        Err(Error::InvalidAnswer) => {
                            self.endpoint.fail(token, tick).map_err(dns_error)?;
                        }
                        Err(error) => return Err(dns_error(error)),
                    }
                }
            }
            self.original.remove(&token);
        }
        for _ in self.original.len()..MAX_QUERIES {
            let Some(query) = self.endpoint.next_query(tick).map_err(dns_error)? else {
                break;
            };
            // Reserve the token before crossing JNI. An ambiguous return can only
            // retire this exact original query and must never trigger another call.
            if !self.original.insert(query.token) {
                return Err(io::Error::other("system DNS token reused"));
            }
            if !self
                .platform
                .current(|| self.platform.begin_system_dns(query.token, &query.bytes))?
            {
                self.original.remove(&query.token);
                self.endpoint.fail(query.token, tick).map_err(dns_error)?;
            }
        }
        for _ in 0..budget {
            let Some(packet) = self.endpoint.poll_packet(tick).map_err(dns_error)? else {
                break;
            };
            policy.check_system_dns_reply(&packet, unix)?;
            self.platform.current(|| publish(&packet))?;
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.endpoint.stop();
        for token in std::mem::take(&mut self.original) {
            self.platform.cancel_system_dns(token);
        }
    }
}

impl<P: PlatformDns> Drop for SystemDns<P> {
    fn drop(&mut self) {
        self.stop();
    }
}

fn dns_error(error: Error) -> io::Error {
    io::Error::other(error)
}
