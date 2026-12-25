<div align="center">

<img src="assets/mach.svg" width="120" alt="">

# mach

**A Linux system monitor that remembers the last hour**

[![License: MIT](https://img.shields.io/badge/license-MIT-2C5FA8)](LICENSE)
[![Rust 1.96 or newer](https://img.shields.io/badge/rust-1.96%2B-15244F)](Cargo.toml)
![Linux with systemd and cgroup v2](https://img.shields.io/badge/linux-systemd%20%2B%20cgroup%20v2-4682C3)
[![English and Vietnamese](https://img.shields.io/badge/ui-English%20%7C%20Vietnamese-B22A18)](#languages)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/rewind-dark.gif">
  <img src="docs/media/rewind-light.gif" alt="The window running live, then going back to the moment the CPU overheated, then returning to now">
</picture>

<sub>Clicking on the moment the CPU overheated, then coming back to now. The numbers in all pictures are test data.</sub>

</div>

mach covers what btop does in a window of its own, written in Rust. It keeps the last hour in memory so you can go back to the moment your machine stuttered, and it says in one sentence what programs are waiting for. *Mạch* is the Vietnamese word for pulse.

The left side is your recent history, with now at the top and older seconds sinking below it. Every CPU column is one core, and the more a cell stands out from the background, the busier that core was. Memory, GPU, disk, network and waiting time run next to it on the same clock. The `−` button in the corner goes further back, up to the full hour.

## Install

You need Rust 1.96 or newer, a Vulkan or OpenGL driver, and a distribution that uses systemd and cgroup v2.

```sh
git clone https://github.com/googlesky/mach
cd mach
./install.sh
```

This builds the program and puts it in `~/.local/bin`, with a launcher entry and an icon. Set `PREFIX` to install somewhere else. To try it without installing, run `cargo run --release`.

## What you can do with it

### Find out why it is slow

The line at the top reads the kernel's pressure counters and names the resource programs are waiting for, then the apps that use the most of it and the ones that wait the longest. Click it to jump to that app. If the numbers don't explain the problem, it says so.

If it was slow a minute ago and is fine now, click that minute in the history. The whole window, tables included, shows the machine as it was then. Press `Home` to come back to now.

### See apps, with their processes grouped

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/apps-dark.png">
  <img src="docs/media/apps-light.png" alt="The Apps tab, with one app selected and its details below the table">
</picture>

Chrome's 53 processes are one row. Containers, services and commands you started in a terminal get a row each. Open a row to see what is inside. Each app has its last two minutes of CPU drawn beside the number, and the biggest numbers in every column have the deepest color. Click CPU, Mem, GPU, Disk or Net above the history to sort by it.

You also get network traffic per app and per process, GPU use per app on NVIDIA and Intel, and each app's share of the power draw.

### Limit, freeze or end an app

Right-click it, or select it and use the buttons in the details pane. It works on your own apps and needs no root. Your desktop session, system services and mach itself are locked, so you can't freeze your way out of your own login.

### Compare two moments

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/compare-dark.png">
  <img src="docs/media/compare-light.png" alt="The Compare tab, listing what changed between two moments two minutes apart">
</picture>

Press `A`, move to another time, press `B`. The Compare tab lists what changed, largest first.

### Catch a memory leak

An app whose memory climbs steadily for five minutes or more is named, with its rate and, when RAM is heading for empty, an estimate of when it runs out.

### Look at single processes and the hardware

<table>
<tr>
<td width="50%">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/processes-dark.png">
  <img src="docs/media/processes-light.png" alt="The Processes tab, with one process selected">
</picture>

</td>
<td width="50%">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/machine-dark.png">
  <img src="docs/media/machine-light.png" alt="The Machine tab, with every core, memory, swap, disks and mounts">
</picture>

</td>
</tr>
<tr>
<td>Every process, flat or as a tree, with terminate, kill, pause and nice.</td>
<td>Every core with its clock and temperature, then memory, swap, disks, network, GPU, power and fans.</td>
</tr>
</table>

## Filter

Type `/` and combine terms with spaces. All of them have to match.

| Term | Matches |
|---|---|
| `chrome` | name or command line, ignoring case and accents |
| `cpu>10` | percent of one core. `<`, `>=`, `<=` and `=` work too |
| `ram>500M` | also `io` and `net`, per second. `K`, `M`, `G`; a bare number is MiB |
| `gpu>20` | percent. `pid`, `nice` and `threads` take numbers too, in the Processes tab |
| `user:root` | owner, in the Processes tab |
| `app:firefox` | part of the app's name. `app=svc:pipewire` matches one app by its exact key |
| `state:D` | state letter, in the Processes tab |
| `!term` | the opposite of any term |

For example, `cpu>5 !user:root` shows the busy processes that aren't root's.

Press `?` in the window for the keyboard shortcuts.

## What it can't see

- Network per app counts TCP only. UDP, QUIC (browsers use it a lot) and traffic from containers are missing. The column's tooltip says how much of the network card's traffic was accounted for.
- Disk traffic of other users' processes needs root. Those cells show a dash.
- The kernel keeps the CPU's power counter for root. A laptop running on battery reports its own draw, so the Power column shows watts there. Otherwise it shows each app's share in percent.
- If your kernel runs a sched_ext scheduler such as `scx_bpfland`, it may ignore CPU limits given in percent. mach then offers 1, 2 or 4 cores in place of percentages, which the kernel enforces under any scheduler. The limit covers what the app is running now and whatever those processes start later. If that turns into an app of its own, such as a new tmux pane, remove its limit separately.
- A sleeping NVIDIA card is left asleep, so it shows no numbers.
- History lives in memory and is gone when you close the window.

## Dark and light

The window opens dark or light to match your desktop. Press `D`, or click the half-filled circle in the top right corner, to switch. Your pick is remembered from then on. Delete the file `mach/theme` in your config directory (`~/.config` unless you moved it) to go back to following the desktop, which mach checks when it starts.

## Languages

English is the default. Click the language code in the top right corner to switch to Vietnamese, or start with `mach --lang vi`. The choice is remembered.

To add a language, copy `lang/vi.po`, translate it, and add one line to `LANGS` in `src/i18n.rs`. `cargo test` fails if a sentence is missing. Right-to-left scripts, scripts the bundled fonts don't cover, and languages with more than two plural forms aren't supported yet.

## Cost

On a laptop with 32 threads and about 1,280 processes, the window uses 3.4% of one core while you look at it and 1.4% when another window has focus. Nothing is drawn while it is minimized or the screen is locked. Memory settles at about 85 MB once an hour of history is full, and 22 MB of that is NVIDIA's monitoring library. Press `M` to turn the animation off.

`mach --headless 60` prints one line per second for a minute without opening a window.

## Working on the code

```sh
cargo test --release
```

Some tests compare the drawn window with the pictures in `tests/snapshots`. Those were drawn on an Intel GPU through Vulkan, so other hardware may show small differences.

The design and the open problems are in `docs/PLAN.md` and `docs/TODO.md`. `docs/media/animate.sh` rebuilds the pictures on this page.

## License

MIT. The bundled fonts, Bricolage Grotesque and IBM Plex Mono, are under the SIL Open Font License; see `assets/`.
