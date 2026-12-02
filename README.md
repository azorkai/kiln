<p align="center">
  <img src="docs/art/banner.png" width="800" alt="kiln, a tiny native USB and SD card image writer in Rust: the three-step window to pick an image, a drive and flash, in a dark window over a blurred copy of itself">
</p>

<h1 align="center">kiln: a tiny native USB and SD card image writer</h1>

<p align="center">
  Flash .iso and .img files to USB drives and SD cards, safely, with verification.<br>
  One small native binary. No Electron, no browser engine, no installer.
</p>

**kiln is a tiny, fast, native USB / SD card image writer written in Rust: an Electron-free
balenaEtcher alternative for Windows, macOS and Linux.** It writes a disk image (`.iso`, `.img`,
`.raw`, also straight from `.xz`, `.gz`, `.zst`, `.bz2` and `.zip` files) to a USB stick or a
memory card, then reads the drive back and checks every byte against the image. It hides your
system drive and internal disks so you cannot pick the wrong one by accident.

Etcher ships a whole Chromium runtime to do this job. kiln is a single 7.7 MB executable
(Windows x86_64 release build, 3.8 MB zipped) with nothing else to install.

<p align="center">
  <img src="docs/screens/select.png" alt="kiln: choose an image and a USB drive" width="860">
</p>

## Features

- **Three steps:** pick an image (file dialog, drag and drop, or an https URL), pick a drive, flash.
- **Compressed images written as a stream:** `.img.xz`, `.img.gz`, `.img.zst`, `.img.bz2` and a
  `.zip` holding one image are decoded on the fly. Nothing is extracted to a temporary file.
- **Verification:** after writing, kiln reads the written range back from the drive (bypassing the
  OS cache) and compares its SHA-256 with what it wrote. Faulty or counterfeit cards show up here.
- **Checksum of the download:** compute the SHA-256 of the image file and paste the checksum the
  distribution publishes; kiln tells you whether they match.
- **Boot check before writing:** kiln looks at the image and warns when a raw copy will not boot,
  for example a Windows installation ISO or another non-hybrid ISO (see the FAQ).
- **Write from a URL:** download and write in one pass, with progress taken from the download.
- **Progress, speed and time left** for writing and, separately, for verifying. Cancel any time.
- **Clear result screen**, and "Eject drive" to remove it safely when done.
- **Live drive list:** drives appear and disappear as you plug them in.
- **Command line** with the same engine: `kiln list`, `kiln write`, `kiln info`, `kiln hash`.

<p align="center">
  <img src="docs/screens/writing.png" alt="kiln writing an image, with speed and time left" width="49%">
  <img src="docs/screens/done.png" alt="kiln result screen after a verified write" width="49%">
</p>

## Supported image formats

| Format | Extension | Notes |
|---|---|---|
| Raw disk image | `.img`, `.raw`, `.bin` | Raspberry Pi OS, Armbian, router firmware, ... |
| ISO image | `.iso` | Hybrid ISOs (most Linux distributions) boot from USB |
| xz | `.img.xz`, `.iso.xz` | Image size read from the xz index, so the size check happens before writing |
| gzip | `.img.gz` | Multi-member files supported |
| Zstandard | `.img.zst` | Multi-frame files supported |
| bzip2 | `.img.bz2` | |
| zip | `.zip` | Exactly one image inside (readme and checksum files are ignored); stored or deflated |

The format is detected from the file's content, not its name. All decoders are pure Rust.

## Safety

Writing an image destroys whatever is on the target drive, so kiln is built around not letting
that happen to the wrong drive:

- **Only removable drives are listed by default:** USB sticks and SD / memory cards. Internal
  disks, NVMe and SATA drives, and large USB hard disks are hidden.
- **The system drive can never be selected**, not even with "Show all drives". kiln marks the
  drive Windows runs from, the one holding the page file, and the one kiln itself was started
  from (on Linux: the disks behind `/`, `/boot`, `/usr`, swap, also through LUKS / LVM; on macOS:
  the disk holding the running system).
- **"Show all drives" asks first**, in red, and every non-removable drive stays marked.
- **Size check:** an image larger than the drive is refused before anything is written. For
  formats that do not store their size (gzip, bzip2) kiln stops at the end of the drive.
- **Confirmation** with the drive's name, size and current volume labels before erasing.
- **The drive is re-checked by the writer:** the elevated writer lists drives again and refuses if
  the target is a system drive or its size changed since you selected it (another drive taking
  the same number after a replug).
- **Safe write order:** kiln first wipes the old partition tables (start and end of the drive),
  writes everything except the first block, and writes the first block (the new partition table)
  last. A cancelled or failed write leaves a drive that looks empty, not a half-written one that
  looks valid.
- **Volumes are locked and dismounted** before writing (Windows: `FSCTL_LOCK_VOLUME` /
  `FSCTL_DISMOUNT_VOLUME`; Linux: udisks2 or `umount`; macOS: `diskutil unmountDisk`), and writes
  go to the raw device with the OS cache bypassed.
- **Least privilege:** the window runs as a normal user. Only the actual write runs elevated, in a
  short-lived helper process (the same executable started with `--helper`), which asks for
  administrator rights through UAC, polkit or the macOS password prompt.

## Download

Prebuilt binaries for Windows (x86-64), macOS (Apple Silicon and Intel) and Linux (x86-64) are on
the [Releases page](https://github.com/azorkai/kiln/releases). Each archive has a `.sha256` file
next to it.

- **Windows:** unzip and run `kiln.exe`. Windows asks for administrator permission when you
  press Flash.
- **macOS:** extract and run `kiln`. The binary is not notarized yet; allow it in System Settings,
  Privacy & Security, the first time.
- **Linux:** extract and run `kiln`. Writing goes through udisks2 (your desktop asks for
  permission) or `pkexec`.

## Build from source

You need a recent stable Rust toolchain (1.95 or newer). No C compiler is needed.

```sh
git clone https://github.com/azorkai/kiln
cd kiln
cargo build --release
./target/release/kiln          # window
./target/release/kiln list     # command line
```

On Linux, install the usual windowing headers first, for example on Debian / Ubuntu:
`sudo apt install libxkbcommon-dev libwayland-dev libgl1-mesa-dev`.

Run the tests with `cargo test`. They never touch a real drive: the write engine is tested
against regular files that behave like a disk (same alignment and size rules), including every
compressed format, cancelling, a drive that returns bad data, and the elevated helper protocol.
`KILN_WRITE_SCREENS=1 cargo test --test screens` regenerates the screenshots headlessly.

## Command line

```text
kiln list [--all] [--json]                 list USB drives and SD cards (--all: every drive)
kiln info <image>                          format, size, and whether it can boot from USB
kiln hash <file>                           SHA-256 of a file
kiln write <image> --to <drive> [--yes] [--no-verify] [--all]
```

`<drive>` is a name from `kiln list`: `PhysicalDrive2` or just `2` on Windows, `sdb` on Linux,
`disk4` on macOS. `<image>` can also be an `https://` URL. Example:

```sh
kiln write ~/Downloads/raspios-bookworm-arm64-lite.img.xz --to sdb
```

Exit codes: 0 success, 1 failure, 2 usage error, 3 refused for safety, 130 cancelled.

## kiln vs balenaEtcher

| | kiln 0.1.0 | balenaEtcher |
|---|---|---|
| Technology | Rust, native (egui) | Electron (Chromium + Node.js) |
| Download size | 3.8 MB (Windows zip) | to be measured |
| Installed size | 7.7 MB (one file, 7,738,368 bytes) | to be measured |
| RAM while idle | to be measured | to be measured |
| Command line | yes | no |
| Streaming .xz / .gz / .zst / .bz2 / .zip | yes | yes |
| Verify after writing | yes | yes |

kiln numbers: Windows 11, release build, measured on the author's machine. The Etcher column stays
empty until it is measured on the same machine; nothing here is estimated.

## FAQ

**Why does kiln warn about my Windows installation ISO?**
USB sticks boot from a partition table (MBR or GPT) at the very start of the drive. Linux
distributions publish *hybrid* ISOs that contain one, so a byte-for-byte copy boots. Windows
installation ISOs are not hybrid: they only carry the El Torito record that CDs and DVDs use, and
their `install.wim` is often larger than FAT32 allows. Written raw, by kiln, `dd` or Etcher, the
stick will not boot. Use Microsoft's Media Creation Tool or Rufus, which build a bootable Windows
stick from the ISO's files. kiln detects this case and asks before writing.

**How is kiln different from Rufus?**
Rufus is a Windows-only tool that can also build bootable drives file by file (Windows installers,
persistence, custom partition layouts). kiln does one thing on all three systems: it writes an
image byte for byte, safely, and verifies it, like Etcher, `dd` or Raspberry Pi Imager's custom
image option. If you need a Windows installer stick, Rufus is the right tool.

**How is it different from `dd`?**
`dd` will happily overwrite your system disk if you mistype one letter, does not decompress, does
not verify, and shows no progress by default. kiln hides system and internal drives, refuses the
system drive outright, decompresses on the fly and checks the result.

**Does kiln need administrator rights?**
Only for the write itself. The window and `kiln list` run as a normal user; when you flash, a
helper process asks for permission (UAC on Windows, polkit on Linux, the password dialog on
macOS).

**Which systems is it tested on?**
The release is tested on Windows 11. The Linux and macOS code is built and unit tested in CI
(drive discovery is tested against captured `sysfs` and `diskutil` data), but it has had less
real-world use so far; reports are welcome.

**Can it write several drives at once?** Not yet.

**My drive shows "Not a removable drive" / is hidden.**
Some USB adapters and large USB SSDs report themselves as fixed disks. Turn on "Show all drives"
(you are asked to confirm) to list them.

## Not affiliated with balena

kiln is an independent project. It is not affiliated with, endorsed by or connected to balena or
balenaEtcher. "Etcher" and "balenaEtcher" are trademarks of their owner; they are mentioned only
to compare the tools.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
