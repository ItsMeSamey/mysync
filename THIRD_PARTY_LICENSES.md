# Managed-shell desktop dependency notices

CenteralSSH includes the modified `process-wrap` 10.0.1 fork from
[watchexec/process-wrap](https://github.com/watchexec/process-wrap), authored
by Felix Saparelli and licensed `Apache-2.0 OR MIT`. The fork is retained in
`crates/process-wrap` and provides process lifecycle and Windows job/terminal
support. Its exact upstream `LICENSE-MIT` and `LICENSE-APACHE` are included
under `process-wrap/` in the executable's notice sidecar.

The desktop embeds Centeral's `SpaceGrotesk.ttf`, licensed under the SIL Open
Font License 1.1. Its exact license is included as `fonts/OFL-SpaceGrotesk.txt`.

This file identifies the bundled font and modified managed-shell dependency;
it is not an exhaustive inventory of all transitive dependencies. Other
components retain their respective licenses.
