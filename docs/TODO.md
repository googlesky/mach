# Things found along the way

Bugs, problems and improvements noticed while working on something else.

## Open

- [ ] The desktop's light or dark setting is read only when the app opens. If Plasma switches by the clock, a running `mach` does not follow. To follow it, listen for the portal's `SettingChanged` signal.
- [ ] Measure the frame count again while the mouse moves over the window, because every `CursorMoved` is one frame.
- [ ] An exec that keeps the same comm, or a process that moves to another cgroup late, takes up to 60 seconds to be noticed.
- [ ] A kittest picture does not prove that a row is inside the visible area: `get_by_label` still finds a clipped row.
- [ ] i18n: some text is fixed in the language that was active when it was made: names from `.desktop` files in the history, the error from `act::run`, and the reason a question was closed in a message on screen (it goes away after 6 seconds).
- [ ] Memory leak detection: an app that loads data steadily for 5 minutes and then stops is still reported for about 3 more minutes. A slow leak on a large, noisy base is reported as steady only from about minute 17.
- [ ] `net::tcp_socks` takes about 2.8 ms per call, nearly all of it in the kernel, which walks the hash table once for IPv4 and once for IPv6. The old query type `TCPDIAG_GETSOCK` (18) may return both in one pass. Try it if the CPU budget gets tight.
- [ ] Intel GPU use per process: the first fd scan is spread over many ticks (2,000 links per tick), so numbers appear about 20 seconds after start. An app that opens `/dev/dri` after its own scan is noticed up to 60 seconds later.
- [ ] CPU limit: the "ignored" label compares against quota × number of units, so an app with only some of its units limited can be labelled wrongly.
- [ ] "No limit" sets an empty `CPUQuota=` until the next boot, so it also drops a limit written in the unit file.
- [ ] Removing a limit also frees processes that the app pinned itself (Zalo and 1Password pin a few processes to P cores) until the app restarts. Doing this right means remembering the old mask.
- [ ] A root process inside an app (for example `sudo` in a terminal) inherits the limit, and a normal user cannot remove it. `mach` reports the permission error.
- [ ] Windows and macOS: no battery, no power, and the reduced motion setting of the system is not read. Press `M` to turn the animation off.
- [ ] Windows: a process suspended by another tool, or by a run of mach that crashed, shows as running and offers no Resume. The wait reason of its threads (`NtQuerySystemInformation`) would tell.
- [ ] Windows and macOS: scripts share one app. All `python` processes are one row, so End reaches every one of them.
- [ ] Windows: affinity masks reach the 64 CPUs of one processor group, so limits by cores are wrong on larger machines.
- [ ] Windows: disks are listed by drive letter, so two letters on one disk are two rows.
- [ ] Windows and macOS: when the system gives no load for the GPU, the GPU column of the apps still shows numbers. In a Windows virtual machine they are the drawing work done by the CPU.
- [ ] Without a GPU, drawing is expensive: in a Windows virtual machine with 4 cores mach took 127% to 233% of a core for the seconds after a key press. The cost of an idle window there has not been measured on its own.
- [ ] The Windows and macOS packages are not signed. Both systems warn on the first start.
- [ ] Pressing `mach --headless` in a Windows terminal returns to the prompt at once, because the program is not a console program. Pipe it (`mach --headless 5 | more`) to wait for it.

## Not testable on this machine

- [ ] Machines with very many cores (roughly over 320 cores at a window width of 1440, over 170 at 900, screen scale 1): each core is narrower than a pixel, so some cores do not show in the history column.
- [ ] i18n: languages with several plural forms, non-Latin scripts (they need another font), right-to-left text, and codes such as `pt_BR` that should fall back to `Name[pt]` are not supported.
- [ ] Several NVIDIA cards with one of them asleep: `Nvml::sample` asks every card, so it would wake that one. The target machine has only one.
- [ ] Reduced motion is read only from KDE (`kdeglobals`). On other desktops, press `M`.
- [ ] NVML counts a card as idle when util is 0, so a load that uses only the encoder (NVENC) leaves watts and temperature up to 15 seconds old.
- [ ] Several NVIDIA cards: if one card is asleep, no card is asked, and card names matched by order can be swapped.
- [ ] Power per app: not tried on a machine with readable RAPL or a discharging battery. There are only tests with hand-computed values.
- [ ] Windows and macOS: only tried on the machines of GitHub Actions. Sensors, GPU load, freezing and limiting need a real desktop. So does a Windows account without administrator rights, which the runners do not have.
- [ ] The Linux package for ARM has only run without a window.

## Done

- [x] Moving the mouse from a column with short process names to one with long names drew the name over the number in the tooltip's first frame: `egui::Grid` lays out with the column widths of the previous frame. Widths are now measured in the frame being drawn, with a test.
- [x] 65 snapshot pictures failed on a machine in another time zone. Tests now use a fixed UTC+7, and were run again in UTC and New York.
- [x] The README said Rust 1.95 but `parlance` 0.1.2 needs 1.96. Corrected, and tried with `install.sh` in a 1.96 container.
- [x] An independent review of the vertical layout found 7 bugs, all fixed, each with a test: stepping back by keyboard and then forward to live left the history column in the past while the strip said "Live" (the same happened when the cursor fell out of the one-hour ring buffer); clicking GPU or Disk in a column head sorted the table by a hidden column; text overlapped in a narrow history column (core group labels, the cursor's time tag, the time span, "now"); Vietnamese column titles lost their sort arrow; clipped names and command lines in the Processes table could not be read in full on hover; the cursor went out of sight when the window got shorter; a machine with no readable cores produced NaN coordinates.
- [x] Chose the vertical layout after putting the two side by side: the history column went back to the left and kept the resource colours, large numbers, menus, details pane and keys of the horizontal version. Table rows are 24 px, so a 1440×900 window shows 31 rows instead of 17 with the details pane closed, and 22 with it open.
- [x] Interface redesign (horizontal version, since replaced): a horizontal timeline over the full width instead of the strata column, one colour per resource, a two-minute CPU trend and cells shaded by size in the tables, the details pane on the right, context menus, a three-column Machine tab.
- [x] Disabled buttons were hard to read in both palettes. Their text now reaches at least 3:1, with a test.
- [x] The button on the verdict strip showed nothing when reached with Tab. It now has a focus ring.
- [x] An independent review of the new interface found 12 bugs, all fixed: action buttons fell outside a short window; the table changed order while a context menu was open; an action from the menu with the details pane closed reported no result; Esc did not close the menu, clear the selection in the Processes tab or return to live; the Delete key was in the shortcut sheet but had no code; the menu used old state while rewound; "Back to live" did not bring the timeline back if it had been scrolled; the CPU trend drew 0% for apps trimmed from the stored snapshot; clicking a resource name did not scroll the table to the top; a blank cell did not say what it meant.
- [x] PgUp, PgDn and the arrows moved the table or the time depending on focus. Now `← →` is always time, and `↑ ↓ PgUp PgDn` is always the table.
- [x] An app started straight from a path showed the whole path as its name. It now shows the last part.
- [x] Dark interface: a half-filled circle next to the language code, the `D` key, a remembered choice, and the desktop's setting by default.
- [x] In English the app name was still "mạch" in the top left corner and the window title. It is now "mach". Any Vietnamese still on screen is data: app names, command lines and process paths.
- [x] Limiting CPU works under sched_ext, by restricting the number of cores with affinity. Measured on a temporary unit with four busy loops: 399% down to 199% (2 cores) and 99% (1 core), and back up when the limit is removed.
- [x] Opening and closing NVML each time the card sleeps and wakes leaked an eventfd inside NVIDIA's library. The handle is now kept, and the card can still sleep while it is open.
- [x] RssAnon was 85 MB after an hour, over the 80 MB target. Accepted: unloading NVML when idle gives back 20 MB but leaks an fd every 15 seconds.
- [x] Renice moves every thread by the same step and keeps the order the app set for itself.
- [x] NVMe temperature is read every 5 seconds (each read can wait up to 45 ms).
- [x] CPU values from ten cores up drop the thousands separator so they do not touch the next column.
- [x] The details pane at 640x480 leaves 3 rows for the table, with a picture test.
- [x] Does memory leak? No. Once the history is full at snapshot 3,600, RssAnon stays flat to snapshot 10,800, with more than ten thousand processes started and ended.
- [x] Dense event marks when the machine keeps hitting and leaving its thermal limit are merged into one run. The same cause getting worse now has its own mark.
- [x] Compare: the whole-machine GPU row counted a sleeping card as 0%. Sleeping cards are now left out, and with every card asleep the row is gone.
- [x] TERM and pause on a process in `session-N.scope` (startplasma, a compositor started from a tty) did not ask first. They now ask and warn about losing the session.
- [x] A container that hit its own memory limit was reported as the whole machine running out of memory. `oom` in memory.events tells them apart, and it is now only a note.
- [x] The sentence "Most of it is swap" appeared even when swap was a small part or lived in zram.
- [x] One mount point with a name that is not UTF-8 made the whole capacity list disappear.
- [x] I/O coverage compared 2 seconds of the apps with 1 second of the disk.
- [x] An `io.stat` longer than the buffer gave wrong numbers. The buffer is 64 KiB, and if it still fills up the file counts as unreadable.
- [x] Software RAID and bcache were counted twice in the disk total.
- [x] The interface still said "Live" when the collector thread had died or was stuck. After 5 seconds without data it now says "No new data".
- [x] One click froze an app with several units (every tmux pane running the same command). It now asks first.
- [x] "and n more processes" filtered by substring. The new `app=` syntax matches the exact app key (`app="cmd:a b"` when it has a space).
- [x] The label "50% limit ignored" was clipped at 640 px. When space is short it uses the short form ("50% ignored"), the state gets space before the name, and hovering still shows everything.
- [x] `mach --lang vi --help` (and a bad argument) now prints the usage in the language of the `--lang` before it.
- [x] Compare: two CPU scales had the same label. The whole machine now says "CPU, all cores" and an app says "CPU/core".
- [x] Settling beat: the bottom of the tracks showed a one-row gap while sliding. Tracks now draw an extra hidden row, as the heatmap does, with a test.
- [x] The GPU track said "0%" while the card slept. With every card asleep the column head says "asleep" and the line is dashed. The tooltip says "asleep" per card, and a card that is awake still has its numbers.
- [x] The lower half of the Machine tab was empty on a portrait screen. When there is room it adds a "History" section (10 minutes of each disk, network card, GPU and sensor). Short windows are unchanged.
- [x] wgpu drew 133 frames in 6 seconds although only 1 frame per second was requested. In steady state it measures exactly 1.0. The burst at start comes from KWin sending 12 to 17 identical `configure` events, which the app cannot stop. Moving the mouse over the window also always redraws (egui's behaviour).
- [x] The machine has no lavapipe: `theme::testkit::harness` pins the integrated GPU.
- [x] `request_repaint()` causes 2 frames per call: use `request_repaint_after(1 ms)`.
- [x] `present` can hang while the window is covered, and a channel would pile up snapshots, so the collector thread writes straight into `Shared`.
- [x] winit on Wayland ignores `with_active(false)`, so opening a test window steals the focus. To measure, run inside a virtual KWin: `dbus-run-session -- kwin_wayland --virtual --no-global-shortcuts`, with a temporary XDG_RUNTIME_DIR and XDG_CONFIG_HOME.
- [x] Phase 2 gate: a real 1440x900 window, 1.3% of one core, 1 frame per second, RssAnon 38 MB, Intel adapter.
- [x] TERM and STOP on a process not yet assigned to an app ran at once without asking. If the app cannot be looked up, it now asks too.
- [x] The strata's ↑ ↓ keys (phase 5) have to give way when the Processes or Apps table has the focus.
- [x] `strata.rs` was over 1,700 lines with its tests (marks and events had already moved to `strata/marks.rs`). The tests are now in `strata/tests.rs` and the settling beat in `strata/pulse.rs`.
- [x] A 7-digit PID was clipped in the table and "1,018 MiB" overflowed the RAM column. Both showed only with real data, so the sample data now has 7-digit PIDs.
- [x] The CPU of a new process was divided by its age, so it spiked and the sum exceeded the machine's total. It is now divided by the whole scan interval. A cap by the thread count at read time wrongly cut processes that had just cleaned up threads. It is gone, and only the cap by core count remains.
- [x] The scale of the Disk and Network tracks was per direction while the printed number was the total. Both now use the total.
- [x] Checked CPU against `top` under high load: 8 busy loops read 98.3 to 100% in both.
- [x] Headless with units, TCP and GPU all connected: 1.94% of one core (target 2.5%).
- [x] The scale labels of the Disk and Network tracks almost touched when both were long ("≤100M≤20M").
- [x] i18n: the interface is English by default, with Vietnamese included, and can be switched while running (the language code button, `--lang`, remembered in `~/.config/mach/lang`). A new language needs one `.po` file and one line in `LANGS`.
- [x] Checked closely while merging: an idle unit has its `cpu.stat` and `io.stat` read only every 4 ticks (up to 8 seconds late, then one tick with a jump); PSI is read only for units with a process running or waiting for disk, and other units get 0 even if `avg10` still has a tail (this affects the "waiting longest" sentence in phase 6).
- [x] Every podman healthcheck run made a new app `sys:libpod-healthcheck-<id64>-…` and cluttered the list.
- [x] `Namer` did not look in the user's flatpak folder.
- [x] Two apps had the same name "Google Chrome" (`app:google-chrome` and `app:com.google.Chrome`).
- [x] `Coverage.io_bytes` was not filled in.
- [x] i18n, phase 6: the verdict took app names through `Arg::Text`, so "Linux kernel" and "Login session {n}" inside a sentence stayed untranslated. `Arg::App` now carries an app name and translates it through `apps::display_name` when shown.
- [x] Asking NVML every 2 seconds can keep a discrete card awake forever (the target machine sets `power/control=auto`). NVML is not called for a `suspended` card, and an idle card is asked less often so it can fall asleep. This follows `gpu::due`, and the Machine tab says "asleep" instead of 0%.
- [x] Phase 7, TCP: a socket can be missing for exactly one tick (`NLM_F_DUMP_INTR`). `net::Flows` keeps the old baseline for two more ticks, removes duplicates by inode, and divides by the time since the baseline. Otherwise the socket's return would count as new traffic.
- [x] The target machine runs the sched_ext scheduler `scx_bpfland`: `cpu.max` can be written but is not enforced. Measured again: a scope with CPUQuota=50% still used 99% of a core with `nr_throttled` = 0, so the limit button had no effect and the Quota rule never fired. The Machine tab now names the scheduler, a warning stands next to the limit button, an app over its limit is labelled "ignored", and a live test measures real CPU (100% under CPUQuota=50%). The `act_unit_*` tests checked only the number written, not the real CPU.
- [x] The target machine throttles from heat with a single busy core (98 to 99°C, 350 to 460 ms per second), so the heat rule hid the disk and CPU rules. Heat under a light load is now only a note and is checked later.
- [x] Measured a 1440x900 window in a separate virtual KWin: 3.08% of one core with focus (14 frames per second), 1.23% without focus, 1.20% covered, 1.11% minimized. Locked screen: 0 frames. RssAnon 61 MB after 40 seconds.
- [x] KWin does not report a covered window, so the app keeps drawing 1 frame per second because it has no focus (1.20% of one core, within target). Minimized gives 0 frames.
- [x] By the first frame with data the window already has focus, so the opening animation runs (22 frames in the first second, measured in a virtual KWin).
- [x] `cargo test` crashed in the graphics driver now and then because every test probed and opened the card. All tests now share one Vulkan device (`theme::testkit`).
- [x] Compare at 640x480 had only about 7 table rows because the A and B boxes and the button row were too tall. They now shrink when the window is short.
- [x] The `M` key turns motion off.
- [x] Clicking the verdict strip jumps to the app.
- [x] Checked TCP per process against the network card while downloading 120 MB with `curl`: 1.60 MB/s, coverage 0.91. The missing part is headers and ACKs.
