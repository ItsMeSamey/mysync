use super::{Backend, Controller};
use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};

const OWN_SESSION: i32 = 42;

#[derive(Clone, Debug)]
enum Hangup {
    Exit,
    Ignore,
    Corpse,
    Exec,
    ReuseForeign,
}

#[derive(Clone, Debug)]
struct Process {
    generation: u32,
    session: i32,
    group: i32,
    live: bool,
    name_port_live: bool,
    hangup: Hangup,
}

impl Process {
    fn new(session: i32, group: i32, hangup: Hangup) -> Self {
        Self {
            generation: 1,
            session,
            group,
            live: true,
            name_port_live: true,
            hangup,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
    Scan(usize),
    Capture(i32, u32),
    Release(i32, u32),
    Hup(i32, u32),
    Kill(i32, u32),
}

#[derive(Default)]
struct World {
    processes: BTreeMap<i32, Process>,
    events: Vec<Event>,
    scans: usize,
    add_on_scan: Option<(usize, i32, Process)>,
    capture_fail_once: Option<i32>,
    session_fail: Option<i32>,
    retirement_fail: Option<i32>,
    hup_fail_once: Option<i32>,
    kill_fail_once: Option<i32>,
    retained: usize,
}

#[derive(Clone, Default)]
struct Model(Arc<Mutex<World>>);

impl Model {
    fn add(&self, pid: i32, process: Process) {
        self.0.lock().unwrap().processes.insert(pid, process);
    }

    fn events(&self) -> Vec<Event> {
        self.0.lock().unwrap().events.clone()
    }

    fn live_in_session(&self, session: i32) -> usize {
        self.0
            .lock()
            .unwrap()
            .processes
            .values()
            .filter(|process| process.live && process.session == session)
            .count()
    }

    fn controller(&self) -> Controller<Self> {
        Controller::new(self.clone(), OWN_SESSION)
    }
}

struct Handle {
    world: Model,
    pid: i32,
    generation: u32,
}

impl Drop for Handle {
    fn drop(&mut self) {
        let mut world = self.world.0.lock().unwrap();
        world.retained -= 1;
        world.events.push(Event::Release(self.pid, self.generation));
    }
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "injected observation failure",
    )
}

impl Backend for Model {
    type Handle = Handle;
    type Identity = (i32, u32);

    fn candidates(&self) -> io::Result<Vec<i32>> {
        let mut world = self.0.lock().unwrap();
        world.scans += 1;
        let scan = world.scans;
        world.events.push(Event::Scan(scan));
        if world
            .add_on_scan
            .as_ref()
            .is_some_and(|entry| entry.0 == scan)
        {
            let (_, pid, process) = world.add_on_scan.take().unwrap();
            world.processes.insert(pid, process);
        }
        // Deliberately include foreign-session PIDs: candidates alone carry no
        // authority, so the actual controller must check captured membership.
        Ok(world.processes.keys().copied().collect())
    }

    fn capture(&self, pid: i32) -> io::Result<Option<Self::Handle>> {
        let mut world = self.0.lock().unwrap();
        if world.capture_fail_once == Some(pid) {
            world.capture_fail_once = None;
            return Err(denied());
        }
        let Some(process) = world.processes.get(&pid) else {
            return Ok(None);
        };
        // Exited/zombie/corpse processes are not live cleanup obligations even
        // when the model retains a name port. Native interpretation is outside
        // this model; these cases exercise the real controller's sequencing.
        if !process.live {
            return Ok(None);
        }
        let generation = process.generation;
        world.retained += 1;
        world.events.push(Event::Capture(pid, generation));
        Ok(Some(Handle {
            world: self.clone(),
            pid,
            generation,
        }))
    }

    fn identity(&self, handle: &Self::Handle) -> Self::Identity {
        (handle.pid, handle.generation)
    }

    fn session(&self, handle: &Self::Handle) -> io::Result<Option<i32>> {
        let world = self.0.lock().unwrap();
        if world.session_fail == Some(handle.pid) {
            return Err(denied());
        }
        Ok(world.processes.get(&handle.pid).and_then(|process| {
            (process.live && process.generation == handle.generation).then_some(process.session)
        }))
    }

    fn retired(&self, handle: &Self::Handle) -> io::Result<bool> {
        let world = self.0.lock().unwrap();
        if world.retirement_fail == Some(handle.pid) {
            return Err(denied());
        }
        Ok(world
            .processes
            .get(&handle.pid)
            .is_none_or(|process| !process.live || process.generation != handle.generation))
    }

    fn hup(&self, handle: &Self::Handle) -> io::Result<()> {
        let mut world = self.0.lock().unwrap();
        world.events.push(Event::Hup(handle.pid, handle.generation));
        if world.hup_fail_once == Some(handle.pid) {
            world.hup_fail_once = None;
            return Err(denied());
        }
        let process = world.processes.get_mut(&handle.pid).unwrap();
        assert!(process.live, "signal attempted after observed exit");
        assert_eq!(
            process.generation, handle.generation,
            "stale signal identity"
        );
        assert_eq!(process.session, OWN_SESSION, "foreign-session signal");
        match process.hangup {
            Hangup::Exit => {
                process.live = false;
                process.name_port_live = false;
            }
            Hangup::Corpse => process.live = false,
            Hangup::Ignore => {}
            Hangup::Exec => {
                process.generation += 1;
                // Preserve the name port, like the native exec transition the
                // wrapper handles. The replacement must be captured again.
                process.hangup = Hangup::Exit;
            }
            Hangup::ReuseForeign => {
                process.generation += 1;
                process.session = 99;
                process.hangup = Hangup::Ignore;
            }
        }
        Ok(())
    }

    fn kill(&self, handle: &Self::Handle) -> io::Result<()> {
        let mut world = self.0.lock().unwrap();
        world
            .events
            .push(Event::Kill(handle.pid, handle.generation));
        if world.kill_fail_once == Some(handle.pid) {
            world.kill_fail_once = None;
            return Err(denied());
        }
        let process = world.processes.get_mut(&handle.pid).unwrap();
        assert!(process.live, "signal attempted after observed exit");
        assert_eq!(
            process.generation, handle.generation,
            "stale signal identity"
        );
        assert_eq!(process.session, OWN_SESSION, "foreign-session signal");
        process.live = false;
        process.name_port_live = false;
        Ok(())
    }
}

fn run(future: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(future);
}

#[test]
fn background_job_in_another_group_is_closed_without_touching_foreign_session() {
    run(async {
        let model = Model::default();
        model.add(10, Process::new(OWN_SESSION, 10, Hangup::Exit));
        model.add(11, Process::new(OWN_SESSION, 11, Hangup::Ignore));
        model.add(20, Process::new(99, 20, Hangup::Ignore));
        let mut controller = model.controller();
        controller.finish().await.unwrap();
        assert_eq!(model.live_in_session(OWN_SESSION), 0);
        assert_eq!(model.live_in_session(99), 1);
        let events = model.events();
        assert!(events.contains(&Event::Hup(10, 1)));
        assert!(events.contains(&Event::Hup(11, 1)));
        assert!(events.contains(&Event::Kill(11, 1)));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::Hup(20, _) | Event::Kill(20, _)))
        );
        let world = model.0.lock().unwrap();
        assert_ne!(world.processes[&10].group, world.processes[&11].group);
        assert_eq!(world.retained, 0);
    });
}

#[test]
fn already_exited_leader_does_not_hide_a_running_background_group() {
    run(async {
        let model = Model::default();
        let mut leader = Process::new(OWN_SESSION, 10, Hangup::Ignore);
        leader.live = false;
        leader.name_port_live = false;
        model.add(10, leader);
        model.add(11, Process::new(OWN_SESSION, 11, Hangup::Ignore));
        let mut controller = model.controller();
        controller.finish().await.unwrap();
        assert_eq!(model.live_in_session(OWN_SESSION), 0);
        assert!(!model.events().contains(&Event::Hup(10, 1)));
        assert!(model.events().contains(&Event::Hup(11, 1)));
        assert!(model.events().contains(&Event::Kill(11, 1)));
        assert_eq!(model.0.lock().unwrap().retained, 0);
    });
}

#[test]
fn exec_replacement_is_recaptured_and_stopped_before_finish_returns() {
    run(async {
        let model = Model::default();
        model.add(10, Process::new(OWN_SESSION, 10, Hangup::Exec));
        let mut controller = model.controller();
        controller.finish().await.unwrap();
        assert_eq!(model.live_in_session(OWN_SESSION), 0);
        let events = model.events();
        let old_hup = events.iter().position(|e| *e == Event::Hup(10, 1)).unwrap();
        let new_capture = events
            .iter()
            .position(|e| *e == Event::Capture(10, 2))
            .unwrap();
        let new_hup = events.iter().position(|e| *e == Event::Hup(10, 2)).unwrap();
        assert!(old_hup < new_capture && new_capture < new_hup);
        assert!(!events.contains(&Event::Kill(10, 1)));
        assert_eq!(model.0.lock().unwrap().retained, 0);
    });
}

#[test]
fn corpse_retirement_still_requires_second_scan_for_late_child() {
    run(async {
        let model = Model::default();
        model.add(10, Process::new(OWN_SESSION, 10, Hangup::Corpse));
        model.0.lock().unwrap().add_on_scan =
            Some((3, 11, Process::new(OWN_SESSION, 11, Hangup::Exit)));
        let mut controller = model.controller();
        controller.finish().await.unwrap();
        let world = model.0.lock().unwrap();
        assert!(!world.processes[&10].live);
        assert!(world.processes[&10].name_port_live);
        assert!(!world.processes[&11].live);
        assert!(world.events.contains(&Event::Hup(11, 1)));
        assert!(world.scans >= 5);
        assert_eq!(world.retained, 0);
    });
}

#[test]
fn partial_capture_failure_retains_and_signals_already_verified_members() {
    run(async {
        let model = Model::default();
        model.add(10, Process::new(OWN_SESSION, 10, Hangup::Ignore));
        model.add(11, Process::new(OWN_SESSION, 11, Hangup::Exit));
        model.0.lock().unwrap().capture_fail_once = Some(11);
        let mut controller = model.controller();
        assert_eq!(
            controller.request_hup().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(controller.members.len(), 1);
        assert!(model.events().contains(&Event::Hup(10, 1)));
        assert!(!model.events().contains(&Event::Hup(11, 1)));
        controller.finish().await.unwrap();
        assert_eq!(model.live_in_session(OWN_SESSION), 0);
        assert_eq!(model.0.lock().unwrap().retained, 0);
    });
}

#[test]
fn uncertain_session_retains_handle_and_never_signals_until_verified() {
    run(async {
        let model = Model::default();
        model.add(10, Process::new(OWN_SESSION, 10, Hangup::Exit));
        model.0.lock().unwrap().session_fail = Some(10);
        let mut controller = model.controller();
        assert_eq!(
            controller.request_hup().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(controller.members.len(), 1);
        assert_eq!(model.0.lock().unwrap().retained, 1);
        assert!(!controller.members[0].verified);
        assert!(!model.events().contains(&Event::Hup(10, 1)));
        model.0.lock().unwrap().session_fail = None;
        controller.finish().await.unwrap();
        assert_eq!(model.live_in_session(OWN_SESSION), 0);
        assert_eq!(model.0.lock().unwrap().retained, 0);
    });
}

#[test]
fn failed_hup_preserves_deadline_and_does_not_block_other_members() {
    run(async {
        let model = Model::default();
        model.add(10, Process::new(OWN_SESSION, 10, Hangup::Exit));
        model.add(11, Process::new(OWN_SESSION, 11, Hangup::Exit));
        model.0.lock().unwrap().hup_fail_once = Some(10);
        let mut controller = model.controller();
        assert_eq!(
            controller.request_hup().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        let deadline = controller.grace_deadline;
        assert!(model.events().contains(&Event::Hup(11, 1)));
        controller.finish().await.unwrap();
        assert_eq!(controller.grace_deadline, deadline);
        assert_eq!(
            model
                .events()
                .iter()
                .filter(|e| **e == Event::Hup(10, 1))
                .count(),
            2
        );
        assert_eq!(
            model
                .events()
                .iter()
                .filter(|e| **e == Event::Hup(11, 1))
                .count(),
            1
        );
        assert_eq!(model.live_in_session(OWN_SESSION), 0);
    });
}

#[test]
fn uncertain_retirement_cannot_be_reported_as_success() {
    run(async {
        let model = Model::default();
        model.add(10, Process::new(OWN_SESSION, 10, Hangup::Exit));
        model.0.lock().unwrap().retirement_fail = Some(10);
        let mut controller = model.controller();
        assert_eq!(
            controller.finish().await.unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(controller.members.len(), 1);
        assert_eq!(model.live_in_session(OWN_SESSION), 1);
        assert!(!model.events().contains(&Event::Hup(10, 1)));
        model.0.lock().unwrap().retirement_fail = None;
        controller.finish().await.unwrap();
        assert_eq!(model.live_in_session(OWN_SESSION), 0);
    });
}

#[test]
fn reused_pid_in_foreign_session_is_not_signaled() {
    run(async {
        let model = Model::default();
        model.add(10, Process::new(OWN_SESSION, 10, Hangup::ReuseForeign));
        let mut controller = model.controller();
        controller.finish().await.unwrap();
        assert_eq!(model.live_in_session(OWN_SESSION), 0);
        assert_eq!(model.live_in_session(99), 1);
        assert!(!model.events().contains(&Event::Hup(10, 2)));
        assert!(!model.events().contains(&Event::Kill(10, 2)));
        assert_eq!(model.0.lock().unwrap().retained, 0);
    });
}

#[test]
fn best_effort_kill_only_uses_verified_retained_members() {
    run(async {
        let model = Model::default();
        model.add(10, Process::new(OWN_SESSION, 10, Hangup::Ignore));
        model.add(20, Process::new(99, 20, Hangup::Ignore));
        model.add(30, Process::new(OWN_SESSION, 30, Hangup::Ignore));
        model.0.lock().unwrap().session_fail = Some(30);
        let mut controller = model.controller();
        assert!(controller.request_hup().is_err());
        controller.best_effort_kill();
        assert!(model.events().contains(&Event::Kill(10, 1)));
        assert!(!model.events().contains(&Event::Kill(20, 1)));
        assert!(!model.events().contains(&Event::Kill(30, 1)));
        // This is fallback signaling, not successful closure: uncertain owned
        // work is still live and its handle remains available for later retry.
        assert_eq!(model.live_in_session(OWN_SESSION), 1);
        assert!(controller.members.iter().any(|m| !m.verified));
        model.0.lock().unwrap().session_fail = None;
        controller.finish().await.unwrap();
        assert_eq!(model.live_in_session(OWN_SESSION), 0);
    });
}

#[test]
fn failed_kill_retains_ownership_for_retry_without_restarting_grace() {
    run(async {
        let model = Model::default();
        model.add(10, Process::new(OWN_SESSION, 10, Hangup::Ignore));
        model.0.lock().unwrap().kill_fail_once = Some(10);
        let mut controller = model.controller();
        assert_eq!(
            controller.finish().await.unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        let deadline = controller.grace_deadline;
        assert_eq!(model.live_in_session(OWN_SESSION), 1);
        assert_eq!(model.0.lock().unwrap().retained, 1);
        controller.finish().await.unwrap();
        assert_eq!(controller.grace_deadline, deadline);
        assert_eq!(
            model
                .events()
                .iter()
                .filter(|e| **e == Event::Hup(10, 1))
                .count(),
            1
        );
        assert_eq!(
            model
                .events()
                .iter()
                .filter(|e| **e == Event::Kill(10, 1))
                .count(),
            2
        );
        assert_eq!(model.live_in_session(OWN_SESSION), 0);
        assert_eq!(model.0.lock().unwrap().retained, 0);
    });
}
