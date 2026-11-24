use std::io;

/// Version-one DNS configuration fields sampled on one identified adapter.
/// This value describes an observation and grants no query or route operation.
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct AdapterDnsSettingsObservation {
    pub interface_guid: u128,
    pub domain: Option<String>,
    pub name_servers: Option<String>,
    pub search_list: Option<String>,
    pub profile_name_servers: Option<String>,
}

pub(crate) trait SettingsAllocation {
    fn text_fields(&self) -> [Option<&[u16]>; 4];
}

pub(crate) fn observation_from_settings(
    guid: u128,
    settings: impl SettingsAllocation,
) -> io::Result<AdapterDnsSettingsObservation> {
    let [domain, name_servers, search_list, profile_name_servers] = settings.text_fields();
    fn owned(field: Option<&[u16]>) -> io::Result<Option<String>> {
        field
            .map(String::from_utf16)
            .transpose()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
    Ok(AdapterDnsSettingsObservation {
        interface_guid: guid,
        domain: owned(domain)?,
        name_servers: owned(name_servers)?,
        search_list: owned(search_list)?,
        profile_name_servers: owned(profile_name_servers)?,
    })
}

pub(crate) fn observe(
    guid: u128,
    mut identity: impl FnMut() -> io::Result<u128>,
    read: impl FnOnce(u128) -> io::Result<AdapterDnsSettingsObservation>,
) -> io::Result<AdapterDnsSettingsObservation> {
    if identity()? != guid {
        return Err(io::Error::other(
            "original Windows interface changed before DNS settings read",
        ));
    }
    let result = read(guid)?;
    if identity()? != guid {
        return Err(io::Error::other(
            "Windows interface changed during DNS settings read",
        ));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Owned<'a> {
        releases: &'a Cell<u32>,
        name_servers: &'a [u16],
    }
    impl SettingsAllocation for Owned<'_> {
        fn text_fields(&self) -> [Option<&[u16]>; 4] {
            [None, Some(self.name_servers), Some(&[]), None]
        }
    }
    impl Drop for Owned<'_> {
        fn drop(&mut self) {
            self.releases.set(self.releases.get() + 1);
        }
    }

    #[test]
    fn exact_guid_and_owned_fields_survive_allocation_release() {
        let releases = Cell::new(0);
        let settings = "192.0.2.53".encode_utf16().collect::<Vec<_>>();
        let value = observe(
            41,
            || Ok(41),
            |guid| {
                observation_from_settings(
                    guid,
                    Owned {
                        releases: &releases,
                        name_servers: &settings,
                    },
                )
            },
        )
        .unwrap();
        assert_eq!(releases.get(), 1);
        assert_eq!(value.interface_guid, 41);
        assert_eq!(value.name_servers.as_deref(), Some("192.0.2.53"));
        assert_eq!(value.search_list.as_deref(), Some(""));
        assert_eq!(value.domain, None);
    }

    #[test]
    fn replacement_rejects_the_observation_and_releases_allocated_settings() {
        let releases = Cell::new(0);
        assert!(observe(41, || Ok(42), |_| panic!("replacement must not be queried")).is_err());
        let mut ids = [41, 42].into_iter();
        assert!(
            observe(
                41,
                || Ok(ids.next().unwrap()),
                |guid| observation_from_settings(
                    guid,
                    Owned {
                        releases: &releases,
                        name_servers: &[]
                    }
                )
            )
            .is_err()
        );
        assert_eq!(releases.get(), 1);
    }

    #[test]
    fn read_and_decode_errors_preserve_cleanup() {
        let releases = Cell::new(0);
        assert!(
            observe(
                41,
                || Ok(41),
                |_| Err(io::Error::other("native read failed"))
            )
            .is_err()
        );
        assert_eq!(releases.get(), 0);
        let err = observe(
            41,
            || Ok(41),
            |guid| {
                observation_from_settings(
                    guid,
                    Owned {
                        releases: &releases,
                        name_servers: &[0xd800],
                    },
                )
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(releases.get(), 1);
    }
}
