// SPDX-License-Identifier: Apache-2.0
//! Synthetic QA only. No real provider approval, mailbox or credentials.
#![forbid(unsafe_code)]
use centeral_owned_mail::*;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    num::NonZeroU64 as Revision,
    path::Path,
};

fn rev(v: u64) -> Revision {
    Revision::new(v).unwrap()
}
#[derive(Clone, PartialEq, Eq)]
struct Control {
    epoch: u64,
    registration: u64,
    device: u64,
    transport: u64,
    proposal: u64,
    direction: Direction,
}
struct Fixture {
    current: Option<Control>,
    scope: Scope,
    google: Option<Revision>,
    microsoft: Option<Revision>,
}
impl LocalPolicy<Control> for Fixture {
    fn current_control(&self) -> Option<&Control> {
        self.current.as_ref()
    }
    fn google_consent(&self, a: Revision) -> Option<Revision> {
        if a == self.scope.account {
            self.google
        } else {
            None
        }
    }
    fn microsoft_consent(&self, a: Revision) -> Option<Revision> {
        if a == self.scope.account {
            self.microsoft
        } else {
            None
        }
    }
    fn mailbox(&self, a: Revision, m: Revision) -> Option<Scope> {
        (a == self.scope.account && m == self.scope.mailbox).then(|| self.scope.clone())
    }
    fn direction(&self, c: &Control) -> Direction {
        c.direction
    }
}
fn fixture() -> (Fixture, Review<Control>) {
    let scope = Scope {
        provider: Provider::Google,
        account: rev(19),
        mailbox: rev(4),
        uid_validity: rev(82),
        oauth_revision: rev(9),
        approval_revision: rev(12),
        direction: Direction::Receive,
    };
    let control = Control {
        epoch: 2,
        registration: 3,
        device: 4,
        transport: 5,
        proposal: 6,
        direction: Direction::Receive,
    };
    (
        Fixture {
            current: Some(control.clone()),
            scope: scope.clone(),
            google: Some(rev(9)),
            microsoft: None,
        },
        Review { scope, control },
    )
}
const RECORD: &[u8] =
    br#"{"qa":1,"sequence":1,"uidValidity":82,"uid":45,"read":true,"flagged":false}"#;
use std::time::{Duration, Instant};
type Record = Position<Control, Vec<u8>>;
type Cursor = Position<Control, WireIdentity>;

// Only three exact generated fixture inputs are admitted. These are known
// SHA-256 test vectors, not a fake hash or a production record verifier.
fn fixture_wire(bytes: &[u8]) -> Result<WireIdentity, Denied> {
    let digest = if bytes == RECORD {
        [117,221,60,10,21,45,206,125,110,221,70,75,211,122,174,78,145,230,175,163,198,69,144,106,175,133,118,195,219,49,219,60]
    } else if bytes.strip_suffix(&[0]) == Some(RECORD) {
        [142,26,175,70,58,5,169,249,117,10,199,112,213,157,34,76,213,29,143,36,88,240,203,26,114,212,59,7,188,200,208,69]
    } else if bytes.strip_suffix(&[1]) == Some(RECORD) {
        [216,253,138,135,73,64,100,209,7,167,1,91,129,32,147,43,242,67,253,253,193,237,67,131,196,157,230,144,236,199,65,207]
    } else {
        return Err(Denied::Changed);
    };
    WireIdentity::from_verified_digest(digest, bytes.len())
}
fn fixture_cursor(row: &Record) -> Cursor {
    Position { scope: row.scope.clone(), sequence: row.sequence, record: fixture_wire(&row.record).unwrap() }
}

struct Receiver<'a> {
    policy: Fixture,
    active: Option<ReceiveScope<Control>>,
    key_registry: Option<AppKeyBinding>,
    deadline: Instant,
    committed: Option<Cursor>,
    directory: Option<&'a Path>,
    #[cfg(test)]
    race: Option<Denied>,
    #[cfg(test)]
    fail_after_publish: bool,
}

// Fixed metadata-only fingerprints. These are synthetic fixture values,
// not a real key, key agreement, or authenticated app proof.
fn fixture_key(revision: u64, transcript: u8) -> AppKeyBinding {
    AppKeyBinding::from_metadata(rev(revision), [1; 32], [2; 32], [transcript; 32]).unwrap()
}
fn receiver<'a>(directory: Option<&'a Path>) -> (Receiver<'a>, Record) {
    let (policy, review) = fixture();
    let scope = ReceiveScope {
        review,
        data: DataScope {
            grant_revision: rev(7),
            local_review: rev(11),
            peer_review: rev(12),
            session: rev(80),
            generation: rev(81),
            app_key: fixture_key(91, 3),
        },
    };
    let record = Position {
        scope: scope.clone(),
        sequence: rev(1),
        record: RECORD.to_vec(),
    };
    (
        Receiver {
            policy,
            key_registry: Some(scope.data.app_key.clone()),
            active: Some(scope),
            deadline: Instant::now() + Duration::from_secs(60),
            committed: None,
            directory,
            #[cfg(test)]
            race: None,
            #[cfg(test)]
            fail_after_publish: false,
        },
        record,
    )
}

// Single-record QA format. Bind the fixed record and every scope field in
// the same durable object. No application wire codec or secret material.
fn encoded(row: &Cursor) -> Vec<u8> {
    let m = &row.scope.review.scope;
    let c = &row.scope.review.control;
    let d = &row.scope.data;
    let mut out = b"QA_RECEIVE_3".to_vec();
    for n in [
        m.provider as u64,
        m.account.get(),
        m.mailbox.get(),
        m.uid_validity.get(),
        m.oauth_revision.get(),
        m.approval_revision.get(),
        m.direction as u64,
        c.epoch,
        c.registration,
        c.device,
        c.transport,
        c.proposal,
        c.direction as u64,
        d.grant_revision.get(),
        d.local_review.get(),
        d.peer_review.get(),
        d.session.get(),
        d.generation.get(),
        row.sequence.get(),
    ] {
        out.extend(n.to_be_bytes());
    }
    let key = &d.app_key;
    out.extend(APP_KEY_BINDING_VERSION.to_be_bytes());
    out.extend(key.registry_revision().get().to_be_bytes());
    out.extend(key.local_fingerprint());
    out.extend(key.peer_fingerprint());
    out.extend(key.transcript_digest());
    out.extend((row.record.length() as u32).to_be_bytes());
    out.extend(row.record.sha256());
    out
}
impl LocalPolicy<Control> for Receiver<'_> {
    fn current_control(&self) -> Option<&Control> {
        self.policy.current_control()
    }
    fn google_consent(&self, a: Revision) -> Option<Revision> {
        self.policy.google_consent(a)
    }
    fn microsoft_consent(&self, a: Revision) -> Option<Revision> {
        self.policy.microsoft_consent(a)
    }
    fn mailbox(&self, a: Revision, m: Revision) -> Option<Scope> {
        self.policy.mailbox(a, m)
    }
    fn direction(&self, c: &Control) -> Direction {
        self.policy.direction(c)
    }
}
impl DataKeyPolicy<Control> for Receiver<'_> {
    fn current_app_key(&self, scope: &ReceiveScope<Control>) -> Option<AppKeyBinding> {
        // Independent synthetic registry row. Never derive it from the
        // presented record/scope. Actual app proof verification is absent.
        if self.active.as_ref() != Some(scope) { return None; }
        self.key_registry.clone()
    }
}
impl ReceiveTransaction<Control> for Receiver<'_> {
    fn authenticate(&self, incoming: &Record) -> Result<AuthenticatedGrant<Control>, Denied> {
        // Synthetic authority only. The private fixture accepts one exact
        // record. In-memory unit tests also exercise other sequences.
        if self.directory.is_some() && (incoming.record != RECORD || incoming.sequence != rev(1)) {
            return Err(Denied::Changed);
        }
        Ok(AuthenticatedGrant {
            scope: self.active.clone().ok_or(Denied::Retired)?,
            sequence: incoming.sequence,
            wire: fixture_wire(&incoming.record)?,
            deadline: self.deadline,
        })
    }
    fn cursor(&self, _: &ReceiveScope<Control>) -> Result<Option<Cursor>, Denied> {
        let Some(dir) = self.directory else {
            return Ok(self.committed.clone());
        };
        let (_, fixed) = receiver(None);
        let fixed = fixture_cursor(&fixed);
        match std::fs::read(dir.join("committed")) {
            Ok(bytes) if bytes == encoded(&fixed) => Ok(Some(fixed)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            _ => Err(Denied::Conflict),
        }
    }
    fn compare_and_commit(
        &mut self,
        grant: &AuthenticatedGrant<Control>,
        expected: Option<&Cursor>,
        row: &Record,
        action: Apply,
    ) -> Result<(), ReceiveFailure> {
        #[cfg(test)]
        match self.race.take() {
            Some(Denied::Retired) => self.active = None,
            Some(Denied::Changed) => self.key_registry = Some(fixture_key(92, 4)),
            Some(Denied::Expired) => self.deadline = Instant::now(),
            Some(Denied::Conflict) => {
                let mut concurrent = row.clone();
                concurrent.record.push(0);
                self.committed = Some(fixture_cursor(&concurrent));
            }
            Some(Denied::LocalApproval) => self.policy.google = None,
            _ => (),
        }
        if self.cursor(&grant.scope)?.as_ref() != expected {
            return Err(Denied::Conflict.into());
        }
        let current = self.authenticate(row)?;
        current.check(row, self)?;
        grant.check(row, self)?;
        if current.wire != grant.wire || current.sequence != grant.sequence {
            return Err(Denied::Changed.into());
        }
        let cursor = Position { scope: grant.scope.clone(), sequence: grant.sequence, record: grant.wire };
        if action == Apply::AlreadyCommitted {
            if let Some(dir) = self.directory {
                File::open(dir)
                    .and_then(|f| f.sync_all())
                    .map_err(|_| ReceiveFailure::Uncertain)?;
            }
            return Ok(());
        }
        if let Some(dir) = self.directory {
            if expected.is_some() {
                return Err(Denied::Conflict.into());
            }
            let tmp = dir.join("pending");
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|_| Denied::Conflict)?;
            f.write_all(&encoded(&cursor)).map_err(|_| Denied::Conflict)?;
            f.sync_all().map_err(|_| Denied::Conflict)?;
            grant.check(row, self)?;
            // After the publication attempt, the only safe failure is
            // uncertainty. Simulate a lost directory barrier after a real
            // successful link, not an actual OS fsync malfunction.
            std::fs::hard_link(tmp, dir.join("committed")).map_err(|_| ReceiveFailure::Uncertain)?;
            #[cfg(test)]
            if self.fail_after_publish {
                return Err(ReceiveFailure::Uncertain);
            }
            File::open(dir)
                .and_then(|f| f.sync_all())
                .map_err(|_| ReceiveFailure::Uncertain)?;
        } else {
            self.committed = Some(cursor)
        }
        Ok(())
    }
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    if args[1] == "emit" {
        std::io::stdout().write_all(RECORD).unwrap();
        return;
    }
    let dir = Path::new(&args[2]);
    assert_eq!(dir, Path::new("/tmp/receiver"));

    let mut bytes = vec![];
    std::io::stdin().take(769).read_to_end(&mut bytes).unwrap();
    assert!(bytes == RECORD);
    let (mut tx, mut incoming) = receiver(Some(dir));
    incoming.record = bytes;
    match args[1].as_str() {
        "crash" => {
            assert_eq!(receive(&mut tx, &incoming), Ok(Apply::Commit));
            std::process::exit(73);
        }
        "replay" => {
            assert!(tx.cursor(&incoming.scope).unwrap().is_some());
            assert_eq!(receive(&mut tx, &incoming), Ok(Apply::AlreadyCommitted));
            println!("REPLAY_OK");
        }
        _ => panic!("unknown fixture mode"),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_consent() {
        let (mut policy, mut r) = fixture();
        let d = Displayed::present(r.clone(), &policy).unwrap();
        policy.google = None;
        policy.microsoft = Some(rev(9));
        assert!(matches!(d.confirm(&policy), Err(Denied::LocalApproval)));
        r.scope.provider = Provider::Microsoft;
        assert!(Displayed::present(r.clone(), &policy).is_err());
        policy.scope.provider = Provider::Microsoft;
        assert!(Displayed::present(r, &policy)
            .unwrap()
            .confirm(&policy)
            .is_ok());
    }
    #[test]
    fn stale_review() {
        for n in 0..10 {
            let (mut policy, r) = fixture();
            let d = Displayed::present(r, &policy).unwrap();
            let c = policy.current.as_mut().unwrap();
            match n {
                0 => c.epoch += 1,
                1 => c.registration += 1,
                2 => c.transport += 1,
                3 => c.device += 1,
                4 => c.proposal += 1,
                5 => policy.current = None,
                6 => policy.scope.uid_validity = rev(83),
                7 => policy.scope.approval_revision = rev(13),
                8 => policy.google = Some(rev(11)),
                _ => c.direction = Direction::Send,
            }
            assert!(d.confirm(&policy).is_err())
        }
    }
    #[test]
    fn replay() {
        let (mut tx, mut p) = receiver(None);
        assert_eq!(receive(&mut tx, &p), Ok(Apply::Commit));
        assert_eq!(receive(&mut tx, &p), Ok(Apply::AlreadyCommitted));
        p.record.push(1);
        assert_eq!(receive(&mut tx, &p), Err(ReceiveFailure::Rejected(Denied::Conflict)));
        p.sequence = rev(3);
        assert_eq!(receive(&mut tx, &p), Err(ReceiveFailure::Rejected(Denied::Gap)));
        p.sequence = rev(2);
        assert_eq!(receive(&mut tx, &p), Ok(Apply::Commit));
        assert_eq!(receive(&mut tx, &p), Ok(Apply::AlreadyCommitted));
        // Equal length, different authenticated wire digest is a conflict.
        *p.record.last_mut().unwrap() = 0;
        assert_eq!(receive(&mut tx, &p), Err(ReceiveFailure::Rejected(Denied::Conflict)));
        tx.committed.as_mut().unwrap().sequence = rev(u64::MAX);
        assert_eq!(receive(&mut tx, &p), Err(ReceiveFailure::Rejected(Denied::Conflict)));
    }
    #[test]
    fn grant_scope_and_cursor_isolation() {
        for i in 0..8 {
            let (mut tx, mut p) = receiver(None);
            let original = p.clone();
            match i {
                0 => p.scope.review.scope.mailbox = rev(55),
                1 => p.scope.review.control.device = 17,
                2 => p.scope.data.grant_revision = rev(55),
                3 => p.scope.data.local_review = rev(55),
                4 => p.scope.data.peer_review = rev(55),
                5 => p.scope.data.session = rev(55),
                6 => p.scope.data.generation = rev(55),
                _ => p.scope.data.app_key = fixture_key(92, 4),
            }
            assert_ne!(encoded(&fixture_cursor(&p)), encoded(&fixture_cursor(&original)));
            assert_eq!(receive(&mut tx, &p), Err(ReceiveFailure::Rejected(Denied::Changed)));
            assert!(tx.committed.is_none());
            tx.committed = Some(fixture_cursor(&p));
            assert_eq!(receive(&mut tx, &original), Err(ReceiveFailure::Rejected(Denied::Changed)));
        }
    }
    #[test]
    fn stale_authority_cannot_commit_or_ack() {
        for failure in [
            Denied::Retired,
            Denied::Expired,
            Denied::LocalApproval,
            Denied::Conflict,
            Denied::Changed,
        ] {
            for duplicate in [true, false] {
                let (mut tx, p) = receiver(None);
                if duplicate {
                    assert_eq!(receive(&mut tx, &p), Ok(Apply::Commit))
                }
                tx.race = Some(failure);
                assert_eq!(receive(&mut tx, &p), Err(ReceiveFailure::Rejected(failure)));
                if failure != Denied::Conflict {
                    assert_eq!(tx.committed.is_some(), duplicate)
                }
            }
        }
    }
    #[test]
    fn review_does_not_grant_data() {
        let (mut tx, p) = receiver(None);
        let displayed = Displayed::present(p.scope.review.clone(), &tx).unwrap();
        assert!(displayed.deadline() > Instant::now());
        assert!(displayed.confirm(&tx).is_ok());
        tx.active = None;
        assert_eq!(receive(&mut tx, &p), Err(ReceiveFailure::Rejected(Denied::Retired)));
        tx.active = Some(p.scope.clone());
        tx.key_registry = None;
        assert_eq!(receive(&mut tx, &p), Err(ReceiveFailure::Rejected(Denied::Retired)));
        tx.key_registry = Some(fixture_key(92, 4));
        assert_eq!(receive(&mut tx, &p), Err(ReceiveFailure::Rejected(Denied::Changed)));
        tx.key_registry = Some(p.scope.data.app_key.clone());
        tx.deadline = Instant::now();
        assert_eq!(receive(&mut tx, &p), Err(ReceiveFailure::Rejected(Denied::Expired)));
    }

    #[test]
    fn restart_checks_durable_scope_before_ack() {
        let path = std::env::temp_dir().join(format!("owned-mail-qa-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        let (mut writer, original) = receiver(Some(&path));
        // Exact old synthetic QA_RECEIVE_1 bytes (no binding metadata).
        let mut legacy = encoded(&fixture_cursor(&original));
        // Version 2 stored full ciphertext rather than its authenticated
        // wire identity. Keep it inert rather than supplying a new hash.
        legacy.truncate(legacy.len() - (4 + 32));
        legacy[b"QA_RECEIVE_3".len() - 1] = b'2';
        legacy.extend(&original.record);
        std::fs::write(path.join("committed"), &legacy).unwrap();
        assert_eq!(receive(&mut writer, &original), Err(ReceiveFailure::Rejected(Denied::Conflict)));
        assert_eq!(std::fs::read(path.join("committed")).unwrap(), legacy);
        let end = legacy.len() - original.record.len();
        legacy.drain(end - (8 + 8 + 32 * 3)..end);
        legacy[b"QA_RECEIVE_2".len() - 1] = b'1';
        std::fs::write(path.join("committed"), &legacy).unwrap();
        assert_eq!(receive(&mut writer, &original), Err(ReceiveFailure::Rejected(Denied::Conflict)));
        assert_eq!(std::fs::read(path.join("committed")).unwrap(), legacy);
        // Retire only this fixture-owned legacy copy before fresh QA case.
        std::fs::remove_file(path.join("committed")).unwrap();
        assert_eq!(receive(&mut writer, &original), Ok(Apply::Commit));
        let (mut reader, mut frame) = receiver(Some(&path));
        assert_eq!(receive(&mut reader, &frame), Ok(Apply::AlreadyCommitted));
        frame.scope.data.app_key = fixture_key(92, 4);
        reader.active = Some(frame.scope.clone());
        reader.key_registry = Some(frame.scope.data.app_key.clone());
        assert_eq!(receive(&mut reader, &frame), Err(ReceiveFailure::Rejected(Denied::Changed)));
        assert_eq!(
            std::fs::read(path.join("committed")).unwrap(),
            encoded(&fixture_cursor(&original))
        );
        for name in ["pending", "committed"] {
            std::fs::remove_file(path.join(name)).unwrap();
        }
        std::fs::remove_dir(path).unwrap();
    }
    #[test]
    fn published_but_unqualified_directory_barrier_is_uncertain() {
        let path = std::env::temp_dir().join(format!("owned-mail-qa-uncertain-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        let (mut writer, original) = receiver(Some(&path));
        writer.fail_after_publish = true;
        assert_eq!(receive(&mut writer, &original), Err(ReceiveFailure::Uncertain));
        let committed = std::fs::read(path.join("committed")).unwrap();
        assert_eq!(committed, encoded(&fixture_cursor(&original)));
        // A separately restored actor inspects the exact durable cursor;
        // the exact authenticated bytes requalify a duplicate, not a write.
        let (mut reader, incoming) = receiver(Some(&path));
        assert_eq!(receive(&mut reader, &incoming), Ok(Apply::AlreadyCommitted));
        assert_eq!(std::fs::read(path.join("committed")).unwrap(), committed);
        for name in ["pending", "committed"] {
            std::fs::remove_file(path.join(name)).unwrap();
        }
        std::fs::remove_dir(path).unwrap();
    }

    #[test]
    fn exact_wire_sequence_and_length_required() {
        let (tx, p) = receiver(None);
        let mut grant = tx.authenticate(&p).unwrap();
        grant.sequence = rev(2);
        assert_eq!(grant.check(&p, &tx), Err(Denied::Changed));
        grant.sequence = p.sequence;
        grant.wire = WireIdentity::from_verified_digest(*grant.wire.sha256(), p.record.len() + 1).unwrap();
        assert_eq!(grant.check(&p, &tx), Err(Denied::Changed));
        assert!(WireIdentity::from_verified_digest([1; 32], 0).is_err());
        assert!(WireIdentity::from_verified_digest([1; 32], 65537).is_err());
        assert!(WireIdentity::from_verified_digest([0; 32], 1).is_err());
    }

}
