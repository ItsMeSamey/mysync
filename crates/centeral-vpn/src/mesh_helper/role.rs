//! Fixed ordinary-consent launcher and verified inherited-channel boundary.
//! Actual helper_entry dispatch follows only with the owned native executor; none is installed here.
use super::{
    channel::{Reader, Writer, split_original},
    host::RetainedHostWrites,
    protocol::{Frame, Side},
    spec::{HostBinding, Result},
};
use crate::{helper_launcher, inherited_socket, protocol::InvokingUser};
use std::io;

/// Synchronous return immediately retains the successfully launched original child.
/// Store this owner in Provider retirement state before any await or transport handoff.
pub(crate) fn launch_original<G>(
    host: HostBinding,
) -> io::Result<(RetainedHostWrites<G>, Option<helper_launcher::NameAliases>)> {
    let (child, aliases) = helper_launcher::launch_mesh_with_ordinary_consent()?;
    Ok((RetainedHostWrites::new(child, host), aliases))
}
/// Caller has already retained the host owner. Any conversion error leaves that child owned;
/// ordinary EOF and actual wait remain required. No fallback executable or socket is tried.
pub(crate) fn take_provider_channel<G>(
    owner: &mut RetainedHostWrites<G>,
) -> io::Result<(Reader, Writer)> {
    let stream = owner.take_transport().map_err(io::Error::other)?;
    stream.set_nonblocking(true)?;
    Ok(split_original(
        tokio::net::UnixStream::from_std(stream)?,
        Side::Provider,
    ))
}

#[derive(Clone)]
pub(crate) struct Bootstrap {
    pub device_names: bool,
    pub device_name_aliases: bool,
    pub host: HostBinding,
    pub underlays: Vec<std::net::IpAddr>,
}

pub(crate) struct Invocation {
    user: InvokingUser,
    provider_pid: u32,
    reader: Reader,
    writer: Writer,
    host: Option<Bootstrap>,
    failed: bool,
    hello_queued: bool,
}
impl Invocation {
    /// Exact args, root/UID, kernel peer credentials, inherited socket and host namespace.
    pub(crate) fn take_inherited() -> io::Result<Self> {
        let inherited = inherited_socket::take_mesh_socket()?;
        let (reader, writer) = split_original(inherited.stream, Side::Helper);
        Ok(Self {
            user: inherited.user,
            provider_pid: inherited.provider_pid,
            reader,
            writer,
            host: None,
            failed: false,
            hello_queued: false,
        })
    }
    /// Partial framing survives a cancelled borrowed wait. No native operation happens here.
    pub(crate) async fn bootstrap(&mut self) -> Result<Bootstrap> {
        if self.failed {
            return Err("original mesh bootstrap failed".into());
        }
        if let Some(host) = self.host.as_ref() {
            return Ok(host.clone());
        }
        // Existing inherited-channel/UID/PID verification completed before this owner
        // was created. This receipt promises only that consent reached the fixed role.
        // Retain the exact pending frame if the borrowed bootstrap wait is cancelled.
        if !self.hello_queued {
            self.writer
                .begin(&Frame::HelperStarted {
                    provider_pid: self.provider_pid,
                })
                .map_err(|error| error.to_string())?;
            self.hello_queued = true;
        }
        self.writer
            .flush()
            .await
            .map_err(|error| error.to_string())?;
        let result = match self.reader.receive().await {
            Ok(Some(frame)) => check_bootstrap(frame, self.provider_pid),
            Ok(None) => Err("original Provider closed before mesh bootstrap".into()),
            Err(_) => Err("original mesh bootstrap channel failed".into()),
        };
        match result {
            Ok(host) => {
                self.host = Some(host.clone());
                Ok(host)
            }
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }
    /// Once-only transfer to the retained executor owner; cached host data is not account proof.
    pub(crate) fn into_owned_parts(self) -> Result<(InvokingUser, u32, Bootstrap, Reader, Writer)> {
        if self.failed {
            return Err("failed mesh invocation".into());
        }
        let host = self.host.ok_or("mesh bootstrap not completed")?;
        Ok((self.user, self.provider_pid, host, self.reader, self.writer))
    }
}
fn check_bootstrap(frame: Frame, expected_provider_pid: u32) -> Result<Bootstrap> {
    frame.validate().map_err(|_| "invalid mesh bootstrap")?;
    match frame {
        Frame::OpenHost {
            device_names,
            device_name_aliases,
            host,
            provider_pid,
            underlays,
        } if expected_provider_pid != 0 && provider_pid == expected_provider_pid => Ok(Bootstrap {
            device_names,
            device_name_aliases,
            host: HostBinding::new(host)?,
            underlays,
        }),
        _ => Err("mesh bootstrap does not match original Provider process".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::spec::HostFields;
    use super::*;
    fn fields() -> HostFields {
        HostFields {
            version: 1,
            lease: [1; 16],
            account: [2; 32],
            local_device: [3; 32],
            provider_instance: [4; 16],
            local: "100.64.1.1".parse().unwrap(),
            mtu: 1280,
        }
    }
    #[test]
    fn bootstrap_comparison_requires_exact_original_process_and_host_shape() {
        // Synthetic comparison input only, not a positive kernel credential/helper launch proof.
        let original = Frame::OpenHost {
            device_names: false,
            device_name_aliases: false,
            host: fields(),
            provider_pid: 42,
            underlays: vec!["192.0.2.1".parse().unwrap()],
        };
        let legacy = serde_json::to_value(&original).unwrap();
        assert!(legacy.get("device_name_aliases").is_none());
        let decoded = Frame::decode(
            &serde_json::to_vec(&legacy).unwrap(),
            super::super::protocol::Side::Provider,
        )
        .unwrap();
        assert!(!check_bootstrap(decoded, 42).unwrap().device_name_aliases);
        let mut enabled = legacy.clone();
        enabled["device_names"] = serde_json::json!(true);
        enabled["device_name_aliases"] = serde_json::json!(true);
        let decoded = Frame::decode(
            &serde_json::to_vec(&enabled).unwrap(),
            super::super::protocol::Side::Provider,
        )
        .unwrap();
        assert!(check_bootstrap(decoded, 42).unwrap().device_name_aliases);
        enabled["device_names"] = serde_json::json!(false);
        assert!(
            Frame::decode(
                &serde_json::to_vec(&enabled).unwrap(),
                super::super::protocol::Side::Provider
            )
            .is_err()
        );
        assert!(check_bootstrap(original.clone(), 42).is_ok());
        assert!(check_bootstrap(original, 43).is_err());
        assert!(
            check_bootstrap(
                Frame::Heartbeat {
                    host: [1; 16],
                    sequence: 1
                },
                42
            )
            .is_err()
        );
        let mut wrong = fields();
        wrong.mtu = 9000;
        assert!(
            check_bootstrap(
                Frame::OpenHost {
                    device_names: false,
                    device_name_aliases: false,
                    host: wrong,
                    provider_pid: 42,
                    underlays: vec!["192.0.2.1".parse().unwrap()],
                },
                42
            )
            .is_err()
        );
    }
}
