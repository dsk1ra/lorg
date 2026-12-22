# lorg

*Lorg* is Gaelic for a track, and for following one. This one is a terminal UI that finds the program behind a problem: what kept the CPU busy at 3 am, what is holding the disk you can't unmount, who has port 5173.

Linux only. Version 0.1, developed on one laptop so far, so check [what works where](#what-works-where) before you [install](#install) it.

## What was busy at 3 am?

![The history tab, with the cursor on a spike at 03:28 and the backup program that caused it](docs/history.png)

A small recorder saves a sample every 15 seconds and keeps 30 days. Move the cursor to the spike, and the table names the programs that were busy then. Here it was `restic`, the nightly backup.

(The screenshots show an invented machine.)

## Why can't I unmount this disk?

![The files tab, showing three processes that hold /mnt/backup, one of them with a lock](docs/files.png)

Type a path in **files**. You get every process that has something in it open, mapped or locked, and the shell you forgot in one of its folders. With `sudo lorg` that includes other users' processes. Nested mounts, loop devices and swap files are listed too, because they keep a disk busy without any process. `x` ends the one you selected.

## Who has this port?

![The net tab, with traffic on top and sockets grouped by process below](docs/net.png)

**net** groups TCP and UDP sockets under the process that owns them. `d` cuts a connection and leaves the program running.

## What is slowing the machine down?

![The procs tab, sorted by CPU](docs/procs.png)

**procs** has CPU, memory, disk I/O, GPU and VRAM for each process, as a list or a tree. `⏎` opens one to show its threads, files, environment and sockets. CPU% is a share of the whole machine: one busy core out of 16 shows as 6%.

## Is the hardware all right?

![The hardware tab: CPU, graphics cards, memory, storage health, sensors, power and network](docs/hardware.png)

**hardware** shows how worn the battery is, how many hours a drive has run and whether it reports errors, next to the usual loads and temperatures. None of it needs root. An NVIDIA card that is asleep stays asleep: lorg waits for something else to wake it.

## How small can the window be?

![One 80x24 terminal split into four panes, each running lorg on a different tab](docs/small.png)

This is one 80×24 terminal with four lorgs in it. As a pane shrinks, columns and panels go in order of importance, and **hardware** swaps its panels for one row per item, at 80×24 on most machines. All five tabs still work at 30×10.

## When another tool fits better

- **btop** if you want themes, a mouse, or macOS and BSD.
- **atop** if the history must be complete. It logs every active process, while lorg keeps at most the 30 busiest of each sample.
- **nvtop** for the load of Intel graphics or of several NVIDIA cards.
- **lsof** and **ss** in scripts. lorg has no plain-text output.

## Install

You need Rust 1.89 or later and a C compiler. Debian 13 and Ubuntu 24.04 install an older Rust by default, so use [rustup](https://rustup.rs) there.

```sh
git clone https://github.com/dsk1ra/lorg
cd lorg
cargo build --release --locked
sudo install -Dm755 target/release/lorg /usr/local/bin/lorg
```

Then run `lorg`. History stays empty until you start the recorder:

```sh
sudo install -Dm644 lorg-record.service /etc/systemd/system/
sudo systemctl enable --now lorg-record
```

To update, pull, build and install again, then run `sudo systemctl restart lorg-record`.

<details>
<summary>Uninstall</summary>

```sh
sudo systemctl disable --now lorg-record
sudo rm /etc/systemd/system/lorg-record.service /usr/local/bin/lorg
sudo rm -r /var/lib/lorg            # the history
rm -rf ~/.config/lorg ~/.cache/lorg # the refresh rate and the size of your NVIDIA card's memory
```
</details>

## Keys

`?` shows them inside lorg. Ending a process or cutting a connection always asks first.

| where | keys |
|---|---|
| anywhere | `1`-`5` or `tab` switch tab, `j` `k` move, `/` filter, `<` `>` refresh faster or slower, `q` quit |
| procs | `⏎` details, `x` terminate, `X` kill, `s` stop or continue, `+` `-` nice, `←` `→` sort column, `r` reverse, `t` tree, `a` kernel threads |
| net | `⏎` owner's details, `d` disconnect, `x` `X` terminate or kill the owner |
| files | `/` path, `⏎` details, `x` `X` terminate or kill the holder, `r` search again |
| history | `←` `→` cursor, `[` `]` shorter or longer span, `,` `.` back or forward, `⏎` zoom in, `n` now |
| details | `←` `→` section, `j` `k` scroll, `x` `X` terminate or kill, `esc` close |

## What works where

lorg is developed on Fedora 45 with an AMD CPU, AMD and NVIDIA graphics and NVMe drives. It has also run in Debian, Ubuntu, Arch and Alpine containers, and against simulated Intel, SATA, LUKS and LVM machines. If yours shows something wrong, please open an issue.

| | shown | not shown |
|---|---|---|
| AMD and NVIDIA GPUs | load, memory, temperature | a second NVIDIA card's own figures |
| Intel GPUs, nouveau | name, whether in use | load, memory, temperature |
| NVMe drives | space, speed, SMART health | |
| SATA, USB, virtual drives | space, speed | health |
| ZFS pools | | the drives in them |

Known limits:

- The terminal must support truecolor. Its theme doesn't matter, as lorg paints its own dark background.
- In a window of middling height, **hardware** leaves out the sensors, power or network panel if it doesn't fit.
- `+` and `-` change the priority of a program's main thread only.
- Sockets of containers that have their own network don't appear.
- The screen stands still while a password prompt is open.

Some parts rely on other programs and are missing without them: drive health needs `udisks2` and systemd's `busctl`, cutting connections needs `ss` (iproute2), acting on other users' processes needs `pkexec` with a polkit agent, and GPU names need `hwdata`.

## Permissions and privacy

lorg runs as you and sees the files and sockets of your own processes. `sudo lorg` shows everyone's. For a single action that needs root, such as ending another user's process, it asks for a password through `pkexec`.

The recorder runs as root and writes to `/var/lib/lorg/history.db`, about 150 MB once it holds 30 days. Every user of the machine can read that file. It has program names, process IDs and load in it, but no command lines. lorg makes no network connections.

On the laptop above, the UI takes 2 to 3% of one core. It uses 9 MB of memory, or 34 MB once NVIDIA's library is loaded because the card is awake. The recorder stays under 1% of one core.

<details>
<summary>Keep the history somewhere else</summary>

`LORG_DB=path` points `lorg` or `lorg record` at another database. For the service, set it with `sudo systemctl edit lorg-record`, along with `ReadWritePaths=` for its folder.
</details>

Licensed under [MIT](LICENSE).
