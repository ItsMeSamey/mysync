# Using MySync

## Devices

1. Create an account on the first device.
2. Select **Invite device**. Enter the private invite on the new device within five minutes.
3. Review the device name and approve the request on the first device.

On Linux, press F5 to refresh pending requests. To stop syncing with another device, select it and choose **Remove device**. Previously synced copies may remain there.

## Apps

Apps lists registrations for this account, including apps installed on other devices. Check the application ID when names match. **Remove app** deletes the selected registration and its synced resources. Local files stay on disk.

## IP connections between your linked devices

MySync handles network connections in the background. Linked devices can sync through the provider when it is running and the devices are reachable. A device can stay in the list while offline.

File transfer and networking are available through the provider APIs. See the [SDK](../crates/centeral-sdk) and [VPN backend](../crates/centeral-vpn).
