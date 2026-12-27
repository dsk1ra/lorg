# lorg

*Lorg* is Gaelic for a track, and for following one. This one is a terminal UI that finds the program behind a problem: what kept the CPU busy at 3 am, what is holding the disk you can't unmount, who has port 5173.

Linux only. Version 0.1, developed on one laptop so far, so check [what works where](#what-works-where) before you [install](#install) it.

## What was busy at 3 am?

![The history tab, with the cursor on a spike around 03:30 and the backup program that caused it](docs/history.png)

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

**hardware** shows how worn the battery is, how many hours a drive has run and whether it reports errors, next to the usual loads, temperatures and watts. None of it needs root, except [the watts of some CPUs](#what-works-where). An NVIDIA card that is asleep stays asleep: lorg waits for something else to wake it.

## Does it fit my window?

From 30 columns by 10 rows up, yes. lorg rearranges itself for the shape it gets.

![Four windows side by side, each 30 columns wide and 50 rows tall: hardware, procs, net and history](docs/tall.png)

Full height and as narrow as it goes: four windows, 30×50 each. Columns drop out in order of importance and the panels stack.

![The hardware tab at 95 columns by 50 rows](docs/half.png)

Half a screen, 95×50. The CPU and the graphics cards share the top, and everything else gets the full width.

![Two windows above each other, each 140 columns wide and 12 rows tall: hardware and history](docs/strip.png)

A strip along the edge, 140×12. **hardware** swaps its panels for one row per item, and **history** puts the programs beside the chart.

![One 80x24 terminal split into four panes, each running lorg on a different tab](docs/small.png)

One plain 80×24 terminal, with four lorgs in it.

Below 30×10, lorg only says how many columns or rows are missing, and ignores every key except `q` and `Ctrl+C` until the window is big enough again.

## When another tool fits better

- **btop** if you want themes, a mouse, or macOS and BSD.
- **atop** if the history must be complete. It logs every active process, while lorg keeps at most the 30 busiest of each sample.
- **nvtop** for the GPU's clocks and video engines.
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

To update, pull, build and install both files again, then run `sudo systemctl daemon-reload` and `sudo systemctl restart lorg-record`.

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
| details | `←` `→` section, `j` `k` `Home` `End` scroll, `x` `X` terminate or kill, `esc` close |

## What works where

lorg is developed on Fedora 45 with an AMD CPU, AMD and NVIDIA graphics and NVMe drives. It has also run in Debian, Ubuntu, Arch and Alpine containers, and against simulated machines with Intel graphics, two NVIDIA cards, SATA drives, LUKS, LVM and ZFS. If yours shows something wrong, please open an issue.

| | shown | not shown |
|---|---|---|
| AMD CPUs with graphics inside | load, temperature, watts; most Ryzen 6000 to 8000 laptops split the watts between CPU and graphics, to within about 3 W | on others the CPU's watts include the graphics |
| other CPUs | load, temperature, watts with `sudo` | |
| AMD and NVIDIA GPUs | load, memory, temperature, watts | |
| Intel GPUs | load of the programs lorg can see, so of all with `sudo` | memory, watts |
| nouveau | name, whether in use | load, memory, temperature, watts |
| NVMe drives | space, speed, SMART health | |
| SATA drives | space, speed, health, temperature, hours, bad sectors | data read and written |
| USB and virtual drives | space, speed | health |
| ZFS pools | space, on each drive of the pool | which drive holds what |

Known limits:

- The terminal must support truecolor and have a font with braille characters, so the plain Linux console won't do. Its theme doesn't matter, as lorg paints its own dark background.
- In a window of middling height, **hardware** leaves out the panels that don't fit and names them in the bottom line.
- Sockets of containers that have their own network don't appear.
- `+` and `-` leave a thread alone if the program gave it a priority of its own.

Some parts rely on other programs and are missing without them: drive health needs `udisks2` and systemd's `busctl`, cutting connections needs `ss` (iproute2), acting on other users' processes needs `pkexec` with a polkit agent, and GPU names need `hwdata` or `pci.ids`.

## Permissions and privacy

lorg runs as you and sees the files and sockets of your own processes. `sudo lorg` shows everyone's. For a single action that needs root, such as ending another user's process, it asks for a password through `pkexec`.

The recorder runs as root and writes to `/var/lib/lorg/history.db`, about 150 MB once it holds 30 days. Every user of the machine can read that file. It has program names, process IDs and load in it, but no command lines. lorg makes no network connections.

On the laptop above, the UI takes 2 to 3% of one core. It uses 9 MB of memory, or 34 MB once NVIDIA's library is loaded because the card is awake. The recorder stays under 1% of one core.

<details>
<summary>Keep the history somewhere else</summary>

`LORG_DB=path` points `lorg` or `lorg record` at another database. For the service, set it with `sudo systemctl edit lorg-record`, along with `ReadWritePaths=` for its folder.
</details>

Licensed under [MIT](LICENSE).
