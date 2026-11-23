# Getting native Linux CAN FD working on a Jhoinrch RH‑02 PRO

My RH‑02 PRO originally showed up as `can0` through Linux's built-in `gs_usb` driver. Classic CAN worked. The catch was in `ip -details link show can0`: the adapter advertised a maximum MTU of 16 and no FD capability. I wanted to use the same SocketCAN application for longer frames with bitrate switching.

I tried the CANable 2.0 web updater's SLCAN FD build (`b158aa7`). That changed the adapter into a USB serial device. For native SocketCAN, the image that worked on my **STM32G431C8T6, 25 MHz RH‑02 PRO** was Elmü’s **Candlelight2.5 - Jhoinrch - STM32G431.dfu**. The author lists the 25 MHz Plus and Elite for this build. The result below is from my PRO. [CANable updater](https://canable.io/updater/canable2.html) · [Firmware compatibility table](https://netcult.ch/elmue/CANable%20Firmware%20Update/#Adapters)

## Flashing the adapter

I disconnected the CAN harness, held BOOT while plugging the adapter into USB, and used dfu-util 0.11. Run `dfu-util -l` first. My adapter appeared as `0483:df11`; alternate setting 0 was internal flash. Its DFU descriptor reported 128 KiB. I backed up that region and wrote only application flash. Substitute your adapter's DFU serial below and use its reported flash size for the backup.

```bash
rev=5f2d69e64933b389f0ece4e752c9ecd54cb61c81
curl -fL "https://raw.githubusercontent.com/Elmue/CANable-2.5-firmware-Slcan-and-Candlelight/$rev/Binary%20Files/Candlelight2.5%20-%20Jhoinrch%20-%20STM32G431.dfu" -o candidate.dfu
echo '821188d899f56ac4700014a08d1ad213972172bd4547a89a6761d7bff42019d9  candidate.dfu' | sha256sum -c -
```

After the checksum passes, save the backup under a fresh filename. This DfuSe image contains its own destination address.

```bash
serial=YOUR_DFU_SERIAL
dfu-util -d ,0483:df11 -S "$serial" -a 0 -s 0x08000000:131072 -U before.bin &&
dfu-util -d ,0483:df11 -S "$serial" -a 0 -D candidate.dfu
```

I read back all 39,138 application bytes and compared them with the payload in the pinned image. They matched. I then replugged the adapter with BOOT released. [Exact DFU file](https://github.com/Elmue/CANable-2.5-firmware-Slcan-and-Candlelight/blob/5f2d69e64933b389f0ece4e752c9ecd54cb61c81/Binary%20Files/Candlelight2.5%20-%20Jhoinrch%20-%20STM32G431.dfu)

## What actually crossed the wire

Linux bound the adapter to `gs_usb` as USB ID `1d50:606f`. I connected it to an STM32 carrier board. With power off, I measured 124 Ω across the carrier alone and 63 Ω with the dongle's terminator engaged. Then I configured the interface and powered the carrier.

```bash
sudo ip link set can0 up type can bitrate 500000 dbitrate 2000000 fd on
ip -details link show can0
pdcan diag status
```

Linux reported MTU 72 and FD enabled. My diagnostic CLI returned `{"operation":"status","pd_enable":false}`. A separate SocketCAN socket captured the request and reply on November 23, 2026:

| Direction | CAN ID | Bytes | FD flags | Payload (hex) |
|---|---|---:|---|---|
| Host → carrier | 0x675 | 16 | 0x05 | 010117f0c4852455c818000000000000 |
| Carrier → host | 0x676 | 16 | 0x05 | 010117f0c4852455c818000000000000 |

Both frames exceeded the eight-byte classic CAN limit and carried the BRS flag. The matching request ID came back on the carrier's reply ID. TX and RX error counters were both zero after the exchange.

Jhoinrch rates the PRO for up to **5 Mbit/s**. What I measured here is **bidirectional CAN FD at 500 kbit/s arbitration and 2 Mbit/s data**, through native Linux SocketCAN. A 5 Mbit/s claim still needs a second node at that data rate and a successful on-wire exchange. [Manufacturer's RH‑02 PRO specification](https://jhoinrch.net/index.php?a=index&aid=125&c=View&m=home)
