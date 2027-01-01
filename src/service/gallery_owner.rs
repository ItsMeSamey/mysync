//! Pinned local application identities. Identity alone cannot authorize a record.
//! A typed exchange still needs an approved pair and verified original writers.
pub(super) const NAMESPACE: &str = "mygallery";
const PACKAGE: &str = "app.itsmesamey.mygallery";
const SIGNER: &str = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Role {
    Phone,
    #[cfg(any(test, all(target_os = "linux", feature = "desktop-owned-data")))]
    Desktop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Candidate {
    pub(super) role: Role,
    pub(super) namespace: &'static str,
    pub(super) resource: &'static str,
    pub(super) label: &'static str,
}

fn candidate(role: Role) -> Candidate {
    Candidate {
        role,
        namespace: NAMESPACE,
        resource: "account-only-v1:mygallery-images-v1",
        label: "MyGallery",
    }
}

// Only called after the provider has validated the installed package principal.
pub(super) fn android(
    package: &str,
    signers: &[String],
) -> Result<Option<Candidate>, &'static str> {
    if package != PACKAGE {
        return Ok(None);
    }
    if signers != [SIGNER] {
        return Err("Original application signing identity changed");
    }
    Ok(Some(candidate(Role::Phone)))
}

#[cfg(any(test, all(target_os = "linux", feature = "desktop-owned-data")))]
pub(super) const EXECUTABLE: &str = "/usr/bin/mygallery";

// The caller checks the canonical executable against the live peer's file.
#[cfg(any(test, all(target_os = "linux", feature = "desktop-owned-data")))]
pub(super) fn linux(
    path: &std::path::Path,
    uid: u32,
    gid: u32,
    mode: u32,
    magic: [u8; 4],
) -> Option<Candidate> {
    (path.as_os_str() == EXECUTABLE
        && uid == 0
        && gid == 0
        && mode == 0o100755
        && magic == *b"\x7fELF")
        .then(|| candidate(Role::Desktop))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn only_pinned_installations_share_the_candidate_resource() {
        let phone = android(PACKAGE, &[SIGNER.into()]).unwrap().unwrap();
        let desktop = linux(Path::new(EXECUTABLE), 0, 0, 0o100755, *b"\x7fELF").unwrap();
        assert_eq!(phone.role, Role::Phone);
        assert_eq!(
            desktop,
            Candidate {
                role: Role::Desktop,
                ..phone
            }
        );
        assert_eq!(phone.namespace, "mygallery");
        assert_eq!(phone.resource, "account-only-v1:mygallery-images-v1");
        assert_eq!(phone.label, "MyGallery");
        assert_eq!(
            android("app.itsmesamey.mygallery.debug", &[SIGNER.into()]),
            Ok(None)
        );
        for signers in [
            vec![],
            vec!["451d06e1441fd8288e80d82b28598c36668478744db78f192c9e17ec459977fd".into()],
            vec![SIGNER.into(), "f".repeat(64)],
        ] {
            assert!(android(PACKAGE, &signers).is_err());
        }
        for path in [
            "/usr/bin/python3",
            "/opt/mygallery",
            "/usr/bin/MyGallery",
            "/usr/bin//mygallery",
        ] {
            assert!(linux(Path::new(path), 0, 0, 0o100755, *b"\x7fELF").is_none());
        }
        for (uid, gid, mode, magic) in [
            (1, 0, 0o100755, *b"\x7fELF"),
            (0, 1, 0o100755, *b"\x7fELF"),
            (0, 0, 0o100775, *b"\x7fELF"),
            (0, 0, 0o100755, *b"#!/b"),
        ] {
            assert!(linux(Path::new(EXECUTABLE), uid, gid, mode, magic).is_none());
        }
    }
}
