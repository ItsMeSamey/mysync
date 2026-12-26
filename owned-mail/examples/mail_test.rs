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
fn main() {
    let args: Vec<_> = std::env::args().collect();
    if args[1] == "emit" {
        std::io::stdout().write_all(RECORD).unwrap();
        return;
    }
    let dir = Path::new(&args[2]);
    assert_eq!(dir, Path::new("/tmp/receiver"));
    let path = dir.join("committed");
    let mut bytes = vec![];
    std::io::stdin().take(769).read_to_end(&mut bytes).unwrap();
    assert!(bytes == RECORD);
    let (policy, review) = fixture();
    let incoming = Position {
        sequence: rev(1),
        record: bytes,
    };
    if args[1] == "crash" {
        assert_eq!(
            classify(&review, &policy, None, &incoming),
            Ok(Apply::Commit)
        );
        let tmp = dir.join("pending");
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .unwrap();
        f.write_all(&incoming.record).unwrap();
        f.sync_all().unwrap();
        std::fs::hard_link(tmp, &path).unwrap();
        File::open(dir).unwrap().sync_all().unwrap();
        std::process::exit(73);
    }
    assert_eq!(args[1], "replay");
    let previous = Position {
        sequence: rev(1),
        record: std::fs::read(&path).unwrap(),
    };
    assert_eq!(
        classify(&review, &policy, Some(&previous), &incoming),
        Ok(Apply::AlreadyCommitted)
    );
    println!("REPLAY_OK");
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
        let (mut policy, r) = fixture();
        let pos = |n, record| Position {
            sequence: rev(n),
            record,
        };
        let p = pos(1, 45);
        assert_eq!(classify(&r, &policy, None, &p), Ok(Apply::Commit));
        assert_eq!(
            classify(&r, &policy, Some(&p), &p),
            Ok(Apply::AlreadyCommitted)
        );
        assert_eq!(
            classify(&r, &policy, Some(&p), &pos(1, 46)),
            Err(Denied::Conflict)
        );
        assert_eq!(
            classify(&r, &policy, Some(&p), &pos(3, 45)),
            Err(Denied::Gap)
        );
        assert_eq!(
            classify(&r, &policy, Some(&pos(u64::MAX, 45)), &p),
            Err(Denied::Conflict)
        );
        policy.current = None;
        assert_eq!(classify(&r, &policy, Some(&p), &p), Err(Denied::Retired));
    }
}
