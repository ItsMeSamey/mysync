# Using the Centeral main app

Centeral connects your devices and lets you share selected resources with other
people. The main pages are **Devices**, **Files**, **Network**, **People**, and
**Apps**. **Settings** contains account and appearance controls. A compact
desktop window uses **Menu**; Android uses its navigation bar and **More**.

This guide describes the current alpha source. Feature availability depends on
the platform and build. The integrated workflows still need native
qualification; this is not a release-readiness or throughput claim.

## If the Linux desktop window is blank

Close Centeral normally, then launch `centeral --software-rendering` from a
terminal. This uses the CPU renderer for that launch and keeps the same account,
files and settings. It may use more CPU. Close normally and launch `centeral`
without the option to return to the usual renderer selection. The option must be
used alone; it does not change a saved preference or diagnose a particular GPU
fault. If it fails, Centeral reports the error instead of trying another renderer.

For older builds without this option, `ICED_BACKEND=tiny-skia centeral` selects
the same existing renderer for that command only. An externally configured
`ICED_BACKEND` still applies to ordinary launches without the new option.

## Set up your devices

Open Centeral and use your existing account, or choose **Create account**.
On an existing device, choose **Add device** from **Devices** or **Settings**
on desktop, or the device-linking action on Android. Create an invite, then use
the welcome screen's option to connect to an existing device. Enter the invite;
Android can also scan its QR code. Review and approve the joining device on the
existing device.

Linked devices belong to the same account and can access its shared resources.
A device's last-observed time is not a promise that it is online. Use its details
to check the full public identity; never send someone your recovery key.

Open **Devices** and read the connection status under the other device's name.
Centeral gives a matching local IPv4 address priority when making a connection.
The status reflects the latest path Centeral observed.

- **Connected · Direct · local address** means the current path uses a peer
  address that matched a local subnet when Centeral selected it.
- **Connected · Direct** means the devices communicate directly.
- **Connected · Via relay** means a relay carries the connection.
- **Connected · Path unknown** means Centeral sees the connection but cannot
  identify its current path. **Linked** alone describes account membership.

If both devices move onto the same local network while connected through a
relay, compatible peers with local address sharing enabled can exchange their
new local IPv4 addresses over the existing encrypted connection. They keep using
the relay until they verify a direct path, then switch without opening a new
session. Peers can also use a verified address from their original connection.

While **Device connections** is active on Linux or Android, search **Devices**
by an installed peer’s IPv4 address. When device names are configured, you can
also search by its full stable hostname. These addresses identify the device.
The connection status tells you how traffic reaches it.

To rename a linked device, open its details in **Devices** (**Details** on Android),
choose **Rename device**, edit **Device name**, then choose **Save**.
**Cancel** leaves the current name unchanged. Renaming can change the readable
DNS alias; the stable hostname and public device identity stay the same. If
the result is uncertain, check the current name before trying again.

## Connect with people and review access

Use **People** to connect another account. Ask the other person to copy their
public ID from **Settings**, then paste all 64 hexadecimal characters into the
connection request. Review the identity before accepting a request.

Groups grant access to their configured resources. **Read only** permits reads;
**Read & write** also permits changes; **Admin** can manage the group. A role
applies to every resource in that group, including resources added later. Grants
combine, so a read-only group does not restrict a write grant from another group.
Review the displayed people, roles and resource identities before confirming a
sharing change. Removing one grant does not erase copies already received.

## Files: send, synchronize, or browse a shared folder

### Send files

Open **Files > Send files**, select the intended person or device, and verify its
identity. Use **Choose files…** to select one or more files for that device.
Review each filename and use **Send this file** to offer it. The recipient accepts
each offer and chooses its destination before the transfer begins.
A one-time transfer does not create a synchronized folder or an ongoing sharing
grant.

On desktop, you can also open a linked device under **Devices** and choose
**Choose files…** in its details. The Send screen keeps that device selected.
Review the files there before offering them.

When the desktop window offers file dropping, select the recipient first, then
drop regular files into **Send files**. Choose **Review dropped files**, check
the destination and use **Send this file** for each offer. **Discard dropped
files** clears the staged selection. On Wayland, use **Choose files…** to open
the system picker.

For a selection of several files, wait for the current transfer to finish before
sending the next file. **Discard remaining selection** leaves previously submitted
offers in transfer history.

On Android, you can also share one or more files from another app and choose
**Centeral**. If the review stays pending, choose **Review file**. Browse filenames
with **Previous file** and **Next file**. If no recipients are available, choose
**Keep draft**, connect a device or person, then return to **Review file**. Return
to the first unsent file, check its information and intended
recipient, then press **Send** for that file. The recipient stays selected while
eligible; the next file waits for the previous transfer to complete and requires
its own **Send**. Receiving shared files does not send them automatically or
replace an existing selection. The displayed name and optional size come from the
source app; they are not proof of a completed transfer. Unsent selections are not
saved after Centeral closes. If the source app's temporary read access expires,
choose **Dismiss** and share the unavailable files again.

In Android **Files > Send files**, **Choose files** opens the document picker
for the selected recipient. Select one or more documents, then review and press
**Send** for each file in order. To change recipients, dismiss the selection and
choose again. Picking or previewing a document does not send an offer.
Android reads the chosen file into Centeral's private staging copy; once
preparation finishes, that copy supports retry without persistent access to the
source document.

On Android, open **Devices** while an incoming offer is waiting and choose
**Review incoming file**. For several offers, the button shows their count.
Centeral opens the offer in **Files > Send files**. Check the filename and sender,
then choose **Save to…** to pick a destination or **Decline** to turn it down.
You can also open **Files > Send files** directly.

Follow the transfer's actual status. Use **Cancel transfer** to stop it, or the
available resume/retry action after an interruption. Keep any reported cleanup
error visible until it is resolved; an offered or partially transferred file is
not a completed delivery.

### Folder sync

Open **Files > Folder sync** and choose **Add folder**. Optionally give the sync
space a name and review its direction and sharing choices. On desktop, select a
local folder and use **Save and sync**. On Android, use **Choose folder**, then
select a folder in the system picker and grant the app access to that folder.

With no groups selected, the space stays on your linked devices. On another
device, attach the available space to a local folder using **Choose local folder**
on desktop. On Android, choose **Set up folder**, then **Choose local folder**.
Review any account-confirmation prompt before using an older saved attachment.

In a wide desktop window with several folders, select a folder to see its sync
direction, schedule, sharing scope, last activity and local path. If a run
fails, select that folder and choose **Review sync error** in its details.
**Show folders needing review** narrows the list to folders that need attention.
**Sync automatic folders** runs the current account’s eligible automatic folders,
including ones hidden by that filter. It skips paused folders.

To let one person read a folder and another contribute, create a group in
**People** for that folder alone. Give the first person **Read only** and the
contributor **Read & write**. On desktop, open the folder's details and choose
**Share with** followed by that group's name. On Android, open **Manage sharing**
and choose **Share folder…** for that group. Review its members and roles before
confirming. Use a separate group for another folder if the same people need
different rights there. Check for other group grants when someone already has
write access.

**Send and receive**, **Send only**, and **Receive only** control what this local
attachment does. They do not replace remote access permissions. Review the
folder's recorded activity and errors; a configured or paused folder is not
necessarily up to date. If initial synchronization fails after saving, retry the
saved attachment instead of adding it again.

Pausing stops new scheduled work after current work finishes. Removing the local
attachment keeps its files. Replacements, deletions and conflicting edits can
retain earlier local copies. On desktop, expand the preserved copies for that folder.
A **Recorded relative path** starts at the local folder root in use when the
copy was made. If you moved the folder, look under its new location using the
same relative path. Older records can show a **Recorded absolute path**. The
record remains visible even if you subsequently moved or deleted the copy.
Review the files before deleting anything. The [CenteralSync guide](../../centeralsync/README.md)
explains the recovery format.

Under **Sync status on devices**, a peer can report a run in progress after this
device has completed its own run. The report shows when the peer observed that
state. If the peer reports its plan, you can also see how many file transfers
and local deletions it has completed. When counts are unavailable, the report still shows
when the peer observed the run and when this device received its report.
On desktop, a previously checked device’s report can refresh after a local sync
while the folder’s details are visible and you still have access. Use
**Check [device name]** again if you need a fresh report. For app-created sync
points on Android, use **Check device** to refresh the report.

### Shared folders and adding files

When available, **Files > Shared folders** browses files held on another device. It does not
replicate a folder or start synchronization. Linux supports one active shared
folder per device. Share a folder, review its path and allowed audience, then
choose **Start sharing**. Reading and adding files require separate approval;
saved permissions elsewhere do not silently enable file additions.

Under **Available to you**, use **Refresh**, then **Browse** the intended folder.
Choose **Save copy of** a file and its local destination. Completion requires the
verified local write and its worker to finish. The source is live; a changed file
may require a fresh selection. Interrupted work is not a completed delivery.

To receive additions on Linux, choose the allowed accounts/groups, explicitly
allow new files, then **Prepare additions** and review the limits before Start.
A new desktop preparation supports up to **64 MiB per file**, sharing a **64 MiB
total receiving budget** across at most eight retained additions. Existing
prepared shares keep their original limits. Desktop and Android senders can add
files up to **64 MiB** only when the recipient supports and approves that limit;
always check the displayed maximum. Legacy upload profiles remain limited to
**16 MiB per file**. Android SAF hosting remains read-only. These are current
implementation limits, not arbitrary-size support or measured throughput.

An authorized sender uses **Check file additions**, chooses a local file, and
reviews its destination and name. Desktop **Add one file** adds a regular file
to the displayed shared-folder root; Android **Add file** uses the selected
destination. The live host's verified limit controls selection. Files are added
under new names only: no overwrite, editing or deletion is enabled. An uncertain
addition is never sent again automatically.

Both senders prepare a private temporary copy with bounded memory before
confirmation. This can require up to 64 MiB of local temporary space, within the
displayed file limit. Cleanup must finish before that space is considered
released; pending cleanup can prevent another addition. On desktop, **Refresh**
retries the original empty-file cleanup. On Android, use **Check result / finish
cleanup** when offered. Unrecognized or changed temporary files are preserved
for recovery. Saved remote receipts and uncertain results remain separate from
local cleanup and do not resume an upload after a restart.

Use **Stop sharing** to join the original share's work and finish receipt and
temporary-file cleanup. Stop does not delete the shared folder or committed
files. Keep any reported recovery information. Send files and Folder sync retain
their independent ownership, limits and workflows.

### Application folders and shared settings

An integration can request that Centeral manage one of its supported folder
sync points. In the desktop **Files > App folders** pane, or through **Apps >
Manage app folders**, review the requesting application, local folder and sync
direction before approving. A request alone does not start a job. Use the
attachment's pause, resume, review or stop controls to manage it. Stopping
management keeps local files and does not automatically remove remote grants.
Do not assign the same local folder to competing sync owners.

On Android, open **Files > App folders > Review request**. Check the app,
**Folder label**, and direction, then choose **Choose folder and approve** and
approve access in the system picker. To remove it, open **Saved folders > Details
and removal**, choose **Remove...**, then confirm with **Remove configuration**.
This keeps local files and Android folder access.

Shared settings use a different primitive: an application can register a shared
key/value resource for configuration, such as a browser extension's settings.
The database merges revisions deterministically per key. Changes to different
keys can coexist; competing writes to the same key choose one revision. This is
not a multi-key transaction or a guarantee that every concurrent edit survives.
Files can still have conflicting edits requiring preserved-copy review. See
[Application settings and sync](application-sync.md) for the SDK contract.

To try shared settings with the reference browser extension, follow its
[Linux Chromium setup](../examples/browser-settings/README.md#build-and-provision).
Provision the settings resource once. In another browser or on a linked device,
connect the extension to the same account after the original resource appears.
Use **Save theme**, **Save spacing** or **Save note** in the extension to sync
that setting.

To share the database with another account, open **Apps** on desktop, select
**Extension settings example**, and find **Extension settings** under
**Resources and access**. Choose **Grant access** beside a group you administer,
review its members and roles, then confirm. On Android, open **People**, select
a group you administer, then follow **Access > Available to share > Extension
settings > Review sharing**. Check its members and roles before **Apply change**.
The grant covers every key in that database. Your linked devices already have
access without a group grant.

## Network: connect applications through tunnels

In **Network > Tunnels**, publish a local service with its address, TCP or UDP
transport, and sharing choices. On another authorized device, select the shared
service. For TCP, choose **Open TCP port** on desktop or **Open TCP listener** on
Android. For UDP, choose **Open UDP port** on either platform. Connect your client
application to the displayed local address; the port is available only on that
device's loopback interface.

A persistent TCP listener can accept successive local connections until it is
closed. UDP keeps separate forwarding sessions for each local source address and
port, so replies return to the client that sent the datagram. These addresses
identify sockets, not applications. UDP preserves datagram boundaries but does
not guarantee delivery.

Use **Stop local UDP port** to stop forwarding on this device. Successful local
Stop does not confirm that the remote service has closed its sockets. Closing a
local port and removing the published service are separate actions. Device and
service permissions still apply; integrations also need their own connection
grant. Revoking that grant withdraws permission to forward. Finish any cleanup
shown for the integration's owned ports.

If cleanup is incomplete, use the displayed retry action on the same saved
entry. Refresh and reopening Centeral do not silently repeat an uncertain Open.
An unknown result or a changed account is not confirmation that the old port has
closed. Preserve that recovery entry rather than opening a replacement to clear
the warning.

SSH and remote desktop run in separate clients. Centeral provides the authorized
connection; the client and service provide their own protocol, login and OS
permissions. There is no embedded SSH or remote-desktop workspace in the main
navigation. Existing standalone clients and their saved configuration remain
available.

## IP connections between your linked devices

Use **Devices** for IP connections between devices linked to the same account.
A connection to another account in **People** is not a linked device. Both ends
must explicitly enable device connections; listing or linking a device does not
activate IP routing.

On Linux desktop builds with VPN support, open another device's details. Under
**Devices to connect**, select up to 32 devices, check **Identity details**, then
choose **Review selected devices**. Check the selected identities and any existing
connections listed to close. If disconnection is required, disconnect them, wait
for cleanup, and review the selection again before **Confirm connection**. Once
the devices agree, use **Enable IP networking…** for the connection you want to enable, review its scope, and choose
**Authorize and set up**. This requires the installed system helper and any
normal system authorization. The other device needs its own authorization too.

On Android, use **Details** in **Your devices** to check the full identities.
Select devices, choose **Review selected devices**, then **Connect selected
devices**. Complete Android's normal VPN authorization if requested. If another
VPN role is active, disconnect it before starting this device-connection flow.

These controls add routes only for the selected device addresses and leave the
Internet route unchanged. DNS is unchanged unless you enable the optional
device-name setting described below for your platform. This is not a
subnet-routing setup. Other
desktop builds do not expose the Linux IP-routing controls. Follow the actual
status: Android's **Devices agreed; local routing is not active** still needs
local setup, as does desktop's **Device connection negotiated. Local IP networking
is not enabled**.
A local active-route status does not by itself prove that an application on the
other device is reachable or establish connection throughput.

On Linux, open the other device's details in **Devices**. Under **IP networking**,
wait for the local route to be installed, then choose **Copy IPv4 address**.
When local DNS is ready, **Copy hostname** appears alongside it. Paste either
value into your external client's host/address field. The other device still
needs to enable IP networking.

Before changing the selection, use **Disconnect all devices** and wait for
cleanup to finish, then review the new selection. If cleanup needs attention,
use **Retry disconnecting all devices** for the original connection; do not
assume it has stopped or create a replacement. Disconnecting these sessions does
not unlink the devices from the account. Restarting the app does not silently
reconnect them: inspect the status and complete any pending cleanup before a
new review.

### Device names on Linux

**Use device names on this computer** is off by default. Select it before
**Enable IP networking…**, then review the DNS scope before **Authorize and set
up**. It provides local DNS for this account's authorized Centeral device
connections, including other peers using the same native host. Unrelated DNS
and the Internet route stay unchanged. It requires a compatible installed
system helper, supported systemd-resolved integration and normal system
authorization.

Selecting the option or seeing an authorization prompt does not make names
ready. Wait for local DNS setup and the device's IP connection to become active;
only then is its stable hostname available with **Copy hostname**. This name
continues to work after a device is renamed.

Readable aliases are enabled only when Centeral can verify that the installed
helper supports them. Otherwise, stable hostnames remain available.

A device has a readable alias when its display name is one valid DNS label:
1–63 ASCII letters, digits or hyphens, beginning and ending with a letter or
digit. Names beginning with `d-` are reserved. Spaces, Unicode and other
characters are not converted or removed. Letter case does not distinguish names.
Use the label followed by the same account suffix as the stable hostname; a
short name alone is not configured.

An alias must be unique among all devices recorded for that account, including
offline and revoked devices. Duplicate names do not select an arbitrary device.
The named device must still have an authorized active connection. Renaming or
revoking a device changes subsequent answers; it does not retract an answer an
application already received. Aliases grant no additional access. Use the stable
hostname when a display name is not eligible or an alias is ambiguous.

An existing native host keeps its original setting. To change it, choose
**Disconnect all devices**, wait for disconnection and any cleanup to finish,
then review and authorize the new choice. The app does not restart connections
or change the setting in place.

### Device names on Android

On Android 10 or later, **Use device names** is off by default. Select it before
**Review selected devices**, review the DNS scope, then complete the normal VPN
authorization if requested. It provides stable names for the selected linked
devices. Other DNS questions use Android's resolver on the current network with
its existing Private DNS policy; Internet traffic keeps its current route.

Device names are unavailable with a named Private DNS provider. Leave this
option off to connect using device addresses. Android 8 and 9 also use device
addresses; their device-name option is unavailable.

An active selected peer shows **Device address**, which you can select for your
external client's host/address field when device names are off. Recovery or
stopping the connection hides the address.

Wait for the connection status to report that selected device routes and
device-name DNS are active. Then use **Show device names** to view and select
the full stable hostname. The same account-qualified alias rules described
above apply on Android; the stable hostname remains available even when the
display name cannot be used as an alias. Neither name grants additional access.
If the current network changes, disconnect the original
device connections, finish any cleanup, and review the connection again.

## Access a subnet through a linked device

Subnet access is experimental. A Linux desktop with VPN support can share an
IPv4 subnet or connect to one. Android can connect to a shared subnet. Only the
approved prefix uses this route. Internet routing and DNS keep their usual settings.

1. On the Linux computer sharing the subnet, open the linked device’s details
   and choose **Check subnet setup**. Complete **Review setup** if prompted.
   Under **Edit settings**, enter the IPv4 prefix and expiry, choose **Review
   settings**, then **Save on this computer**. Choose **Send settings to** the
   named device to advertise the offer. The receiving device still needs to
   approve and select the prefix.
2. On a Linux device connecting to the subnet, open the router’s details and
   choose **Check subnet setup**, then **Review setup for** the advertised
   prefix. Return to that control after each review. Choose **Save addresses**
   if prompted, then **Approve subnet**, **Select subnet**, and finally **Set up
   local access**. On Android, open **Network access** for the router, complete
   **Review setup** and **Review addresses** if shown, then use **Review prefix**,
   **Select prefix**, and **Review connection**. Check the device, prefix and
   expiry before confirming. Complete the usual system authorization if prompted.
3. On the sharing computer, open the requesting device’s subnet details, choose
   **Review access to** the requested prefix, and check the device and expiry
   before **Accept request**. Complete system authorization when prompted. On
   the connecting device, look for **Local route enabled; remote routing is not
   verified** on Linux or **Approved network route active** on Android. These
   statuses describe setup on that device.

A Linux router tracks up to 1,024 distinct connections in one session, including
connections that have ended. At capacity, existing connections can continue and
new ones cannot start. To make room, choose **Stop subnet access** on Linux.
Stopping interrupts current connections. Wait for cleanup to finish and use
**Retry cleanup** if shown before reviewing a new request. On Android, use
**Stop and finish cleanup** to end your connection. Starting again requires a
new review.

## Internet routing

**Network > Internet** is separate from application tunnels. A build without its
platform backend reports that internet routing is unavailable. In Linux builds
with VPN support, review the displayed system-setup requirements first; opening
this page does not install a helper or start routing.

When available, use **Check my devices** to ask your connected linked devices
whether they’re accepting internet routing requests. Use **Check next devices**
if it appears. **Device checks** counts attempts. If a check produces no confirmed
answer for a device, its sharing status is unknown. If the device list changes,
refresh it before checking again.

Choose a device yourself to check its current status, then open **Review
connection**. The device checks leave your selection and routing unchanged.

The connection flow identifies the exit device and reviews the requested access
and permission duration. Hosting must be enabled explicitly, and each incoming
request requires approval. A Linux host offers IPv4 by default. Choose **Offer
IPv4 and IPv6** before **Start accepting requests** to offer both address families
for that hosting session. The host needs configured IPv6 support. DNS continues
to use the host’s configured IPv4 resolvers. To change the offer, stop hosting
and wait for cleanup before starting again. Each approval shows the address
families being offered.

To require a dual-stack offer, select **Require IPv6 as well as IPv4**. On
Android, the choice is before **Review connection**. On a Linux desktop with
VPN support, find it under **Routing addresses** in the connection review.
The IPv4-only choice declines a dual-stack offer and blocks IPv6 while
internet routing is active.

Internet-only access and access to private networks are separate choices. Review the exit device's DNS service as part of approval;
the permission applies to that device, access scope and duration. Complete the
normal system authorization when requested.
To stop using an exit device, choose **Stop connection** on Linux or **Stop**
on Android. Follow the host action shown. An active host shows **Stop sharing
internet** on Linux or **Stop sharing** on Android. If cleanup is incomplete,
use **Retry cleanup** or, in Android hosting, **Finish closing**. A pending
request or incomplete cleanup does not indicate an active connection.
A suspended connection can keep traffic blocked until you explicitly stop it and
cleanup finishes. **Retry cleanup** does not create a new connection.

These controls do not establish full mesh/subnet-routing parity or working
routing on every platform. Actual route restoration, DNS behavior, internet
reachability and throughput still require platform qualification. Do not infer
LAN selection or bandwidth from a device being listed; use measured connection
information where available.

## Existing standalone apps and local permissions

The standalone [CenteralSSH](../../centeralssh/README.md) and
[CenteralSync](../../centeralsync/README.md) apps retain their own instructions.
Desktop native folder sync uses the saved CenteralSync configuration. Preserve
standalone ownership and avoid having two applications manage the same local
attachment concurrently.

Android keeps each app's local settings and folder grants separate. Existing
standalone attachments stay with that app. Attaching an available sync space in
the main app does not require deleting its folder, recreating the account, or
uninstalling the standalone app.

The Apps page shows registered integrations and their shared resources. Removing
saved integration data is not OS permission revocation. On desktop, the main app
waits for its Centeral-managed folder work to stop before unregistering; local
files remain. Desktop integrations share the current OS user's trust boundary.
