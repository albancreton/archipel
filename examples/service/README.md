# Running the daemon as a service

Use this when sessions should go on while apps come and go, or when the machine is reached remotely: the operating system starts `archipeld` at login and restarts it if it stops.

`archipeld` already runs the way a service manager wants: in the foreground, logging to stderr, stopping cleanly on SIGTERM. So a service is one small file. Two are here, with three placeholders to fill in:

| Placeholder | What goes there |
|---|---|
| `__ARCHIPELD__` | The full path of the daemon program, for example the output of `command -v archipeld`. Your own build if you have addons of your own (`examples/own-daemon`) |
| `__PATH__` | The `PATH` the daemon runs with. It must contain the adapters (`claude-agent-acp`, `pi-acp`), `node`, and the harnesses (`claude`, `pi`). Your shell's `$PATH` is the simple choice |
| `__HOME__` | Your home folder (macOS file only, for the log) |

The `PATH` line is the one that goes wrong. A service does not get your shell's `PATH`. The daemon also looks where npm, nvm, Volta, Bun, Homebrew and the harnesses' installers put programs, and starts one it finds there with that folder first on its `PATH`, so the usual installs are found without it; a program kept anywhere else is not, and its agent is then listed as `not_installed`. To see what a service would find, run `archipeld agents` with its environment, e.g. `env -i HOME=$HOME PATH=/usr/bin:/bin archipeld agents`.

## macOS

```sh
sed -e "s|__ARCHIPELD__|$(command -v archipeld)|" -e "s|__PATH__|$PATH|" -e "s|__HOME__|$HOME|" \
  dev.archipel.archipeld.plist > ~/Library/LaunchAgents/dev.archipel.archipeld.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.archipel.archipeld.plist

launchctl print gui/$(id -u)/dev.archipel.archipeld | head     # is it running?
tail -f ~/Library/Logs/archipel.log                           # what it says
launchctl bootout gui/$(id -u)/dev.archipel.archipeld           # stop and unload
```

## Linux

```sh
mkdir -p ~/.config/systemd/user
sed -e "s|__ARCHIPELD__|$(command -v archipeld)|" -e "s|__PATH__|$PATH|" \
  archipeld.service > ~/.config/systemd/user/archipeld.service
systemctl --user daemon-reload
systemctl --user enable --now archipeld

systemctl --user status archipeld          # is it running?
journalctl --user -u archipeld -f          # what it says
systemctl --user disable --now archipeld   # stop
loginctl enable-linger "$USER"           # optional: keep it running when you are logged out
```

## Things to know

- **After replacing the program, restart the service.** It keeps running the old one until then: `launchctl kickstart -k gui/$(id -u)/dev.archipel.archipeld`, or `systemctl --user restart archipeld`. A restart interrupts running turns; the sessions and their history stay.
- **Going back to an older program may not work.** A newer daemon brings `log.sqlite` up to its own version when it starts, and an older one does not start on a file of a version it does not know. It says so and names the file; moved away, the daemon starts with an empty log, and the sessions the harnesses still have are listed and loaded again when opened.
- **The daemon's files** are in `~/.archipel` (`archipeld --help` lists them). Add `--home DIR` to the program arguments for another place. Where a service runs without `HOME` set, that is required: the daemon does not start when neither `--home`, `ARCHIPEL_HOME` nor `HOME` says where its folder is.
- **One daemon per home folder.** A second one started on the same folder does not start: the first holds `daemon.sock.lock` there for as long as it runs. An app that starts the daemon itself (`examples/node/daemon.ts`, `examples/swift/Daemon.swift`) first checks whether one answers, and then uses the service.
- **A daemon that cannot start or cannot go on ends with a failure, and says why** as the last thing in its log: a `config.json` it cannot mean, with `--ws` a `ws-token` that holds no token, or its own work ending without being asked to (a fault in an addon). The service manager then starts it again, which helps in the last case only.
- **How much it says** is a level: `info` unless told otherwise, which is an agent starting or stopping with the reason, apps coming and going, sessions made and removed, and every failure. For more while looking for a fault, add `--log debug` to the program arguments, or `ARCHIPEL_LOG=debug` to the environment next to `PATH` (`<key>ARCHIPEL_LOG</key><string>debug</string>` in the macOS file, `Environment=ARCHIPEL_LOG=debug` in the Linux one), and restart the service. `trace` adds a line for every message. No level writes a token or what a message holds, so the log can be shown to somebody else. `archipeld --help` lists the levels.
- **Remote access** (`--ws ADDR`) is one more argument: see `docs/remote.md`.
- **systemd stops trying** after five failed starts within ten seconds (its default, not something this unit sets). `systemctl --user reset-failed archipeld` clears that.
- **The adapters and harnesses stop with the service.** A daemon that is stopped asks each adapter to end, with everything the adapter started, and kills what is left two seconds later; it exits once they are gone. On Linux systemd also ends every process the daemon started, which covers a daemon that was killed.
- **Windows** is not covered: the daemon does not run there yet.

How far this was checked:

- **macOS: run by hand on 2026-11-23** (macOS 27, on a test home folder). Loaded with the commands above, the daemon started and a Claude session was made and deleted through it. Killed with `kill -9`, launchd started it again. `launchctl kickstart -k` restarted it. `bootout` stopped and removed it. With `PATH` set to `/usr/bin:/bin`, the agent failed with "could not start the agent: node: No such file or directory", as described above.
- **Linux: run by hand on 2026-11-24** (Pop!_OS 24.04, systemd 255, on a test home folder). `systemd-analyze --user verify` accepted the unit. Enabled with the commands above, the daemon started, `archipel agents` reported Claude ready, and a Claude session ran a turn and was deleted through it. Killed with `kill -9`, systemd started it again and the session was still listed. `systemctl --user restart` restarted it. A `SIGTERM` ended it cleanly and systemd left it stopped, as `Restart=on-failure` says. With `PATH` set to `/usr/bin:/bin`, the agent failed with "could not start the agent: claude-agent-acp: No such file or directory". `disable --now` and removing the file left nothing behind.
- The tests only lint the macOS file (`plutil -lint`).
