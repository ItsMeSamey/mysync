# Centeral process-wrap patch

Upstream: process-wrap 10.0.1, https://github.com/watchexec/process-wrap,
commit ca45003a831ac125e6673b8759430e5ef33cc1db.
Crates.io archive SHA-256: 1f21b97672d2dc848e7b25701ab4535618b92f4861c13cc3f7f7bed52ad3c8da.
Original Apache-2.0/MIT licenses and source are retained.

The only upstream source change is in src/windows.rs: a Job completion-port
notification is terminal only for JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO. Other
notifications are drained under the original finite wait budget; only the
actual timeout is a retry, while all other API errors are propagated. There
are no added unsafe blocks or FFI calls. The existing safe JobObject API,
suspended assignment/resume, kill-on-close, and Unix setup are unchanged.

This staged patch has not been compiled or executed. Shared-host regressions
must verify Windows child/descendant settlement and error paths before runtime
qualification; ordinary main-child exit is not whole-Job cleanup evidence.
