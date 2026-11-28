# Node commissioning and carrier placement

Each STM32 has an immutable 96-bit UID. The normal firmware uses volatile CAN
addresses. A board reports its UID even while it is waiting for an address or
has encountered a claim conflict. Discover it or listen for a carrier's button
event with the host CLI.

```sh
pdcan scan --interface can0
pdcan listen-button
```

## Hostless allocation

| Address | Use |
| --- | --- |
| 0 | Broadcast |
| 1–31, 128–254 | Individually claimed nodes, including bench carriers |
| 32–127 | Twelve aligned blocks of eight for backplanes |
| 255 | Reserved |

Within a block, offset zero addresses the backplane, offsets one through six
address physical carrier slots, and offset seven is reserved. For example, a
backplane that owns 32 can assign 35 to slot 3. Independent devices such as a
future display can use a single address without owning a block.

A backplane listens for incumbent claims and sends two proposals with separate
nonces and UID-dependent delays. It then waits for objections and announces
ownership. The operational address becomes usable after successful transmission
of that announcement. Failed transmissions use new arbitration tokens and
back off. An established owner defends its block against a new claimant.
Contenders of equal standing compare full UIDs, with the lower UID winning.
The losing node tries another available block. Joined racks retain autonomous
operation without a host. Changing physical topology during a firmware update
is unsupported.

Before a planned firmware activation the backplane retains a hint of its
confirmed base in SRAM. The installed bootloader must reserve that SRAM space.
For existing prototypes, upgrading the application over CAN enables enumeration;
flashing the current backplane bootloader over SWD also enables the retained
hint. On a matching reset an empty backplane can reclaim
that base without any carrier response. If the hint is absent the backplane
can recall live assignments using its UID. A carrier can defend its parent's
block while the parent is absent. An inconsistent live binding or a competing
owner for a block with witnessed live children requires local recovery. A
stale SRAM hint alone can fall back to another block. Commissioning does not
change a carrier's power policy or backplane fan settings.

## Carriers and placement

Rev A has no electrical slot-select contact. Assign its carrier a free
individual address after startup, then survey slots using the board buttons.
The button identifies the carrier by UID even before it receives an address.
The UID and aliases in a deployment survive carrier resets. The temporary
address clears on carrier reset.

```sh
pdcan assign 00112233445566778899aabb 17
pdcan topology build
```

The slot-capable design electrically selects one carrier at a time and
correlates its CAN response with a challenge from that specific backplane.
A carrier confirms its UID, parent, one-based slot and address. An independent
carrier reset clears its assignment so the parent can commission it again.
The selector wiring requires physical verification on the revised hardware.

## Diagnosis and recovery

`pdcan doctor --live` can correlate UID discovery with allocation faults even
when normal addressed traffic is suspended. A fault reports the disputed
address, discovery nonce, and a reason such as an occupied individual address,
an exhausted allocation pool, or inconsistent slot evidence. On slot-capable
hardware each disputed slot also reports its address and whether two carriers
answered, the selected carrier failed to confirm, or several survey attempts
collided. A slot with no reply is an ordinary survey result. After correcting
the cause, restart enumeration of one backplane or discard a carrier's
temporary assignment by addressing its UID.

```sh
pdcan clear-node 00112233445566778899aabb
```

The commissioning indicator has slow pulses while listening, double pulses
during a claim, short regular pulses during survey, a heartbeat while operating,
triple pulses during retry, and a long–short–long fault signal. Rev A disables
the LED output because of its known LED1 assembly issue.
