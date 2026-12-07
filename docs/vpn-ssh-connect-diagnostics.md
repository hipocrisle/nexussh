# VPN SSH connection failures

A VPN SSH timeout is not proof that the destination SSH server is down. Check
whether the failure occurs during sidecar startup, SOCKS establishment or SSH
identification/key exchange. Authentication is a later phase.

## Connection diagnostics

Timeout errors identify the selected transport, phase and target port. They never
contain credentials. Transport milestones have a bounded 64-entry buffer separate
from the 400-entry protocol-event buffer, so established sessions producing output
cannot erase the milestones. The protocol-event section remains global and can
contain events from other sessions; do not attribute every event to the failed
connection. Concurrent connection attempts can still interleave milestones.

Handshake byte counters and the presence of a server identification line are
recorded even when the connection deadline cancels the handshake. No packet
bodies or authentication data are retained. The observer freezes before auth.
A sidecar that exits before opening its SOCKS listener is reported immediately;
the outer connection deadline still bounds startup and key exchange.

## VPN selection

A pinned exit that disappears from a refreshed profile fails closed rather than
silently using the first exit or an automatic exit. Empty/missing vault UUIDs
fail before launching the sidecar. Automatic selection remains unchanged.
There is no automatic direct fallback.

## Verification

`node tests/test_vpn_exit.mjs` exercises actual TypeScript selection and credential
resolution using synthetic profile/vault values. Native `sshlog::tests` floods
protocol events and checks that transport notes survive while both buffers stay
bounded. The existing transport observer harness covers fragmented identification,
empty reads, EOF and byte counters. Windows packaging and tests run in the SSH
transport diagnostic workflow; a successful CI build is not proof that a user's
connection problem is fixed. Confirm the affected connection on the user's device.
