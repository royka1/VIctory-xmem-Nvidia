# Contributing

Bug reports, measurements from other cards and fixes are welcome. Agents
(and people) changing the code: read [AGENTS.md](AGENTS.md) first. The
work in progress is in the open issues:
https://github.com/CrumbleCode/VIctory-xmem-Nvidia/issues

**Never post game data** (dumps, shader containers, saves) or links to it.
Keep the game's, its characters' and its engine's names out of issues,
commits and code: "the title", and programs by their 16-digit hash.

## Reporting a problem

Open an issue with the bug form. Every report needs:

1. `./run.sh doctor`, its whole output.
2. The play log of the run that showed it: the newest
   `local/run/play-*.log` (compress it if it is large). It holds your card,
   driver and settings.
3. Card, driver version, kernel, distribution, desktop (X11 or Wayland),
   Proton, RAM.
4. What you did, what you saw, and what you expected; how long into the run;
   whether it happens every run.
5. A screenshot or a short clip if it is about the picture.

### Labels

| Label | Meaning |
|---|---|
| `needs-logs` | We cannot look into it without the doctor's output and the play log |
| `needs-repro` | We could not make it happen; steps or a recorded input (`VICTORY_INPUT_RECORD`) help |
| `driver` | Depends on the NVIDIA driver or kernel modules (version, open modules, No Snoop, BAR) |
| `card-memory` | Out of card memory, the frame rate falling over time, grey or missing textures |
| `picture` | Wrong colours, black or deformed things, flicker |
| `performance` | Frame rate, hitches, stalls |
| `crash` / `hang` | The game ends or stops answering |
| `other-card` | Measurements or problems on a card not tested here (only an RTX 4070 is) |
| `upstream` | Belongs to VIctory or VIctory-xmem upstream |

### The needs-logs process

An issue without the doctor's output or the play log gets `needs-logs` and a
comment saying what is missing. Once they come, the label goes. An issue that
has had `needs-logs` for 14 days without an answer is closed; it is opened
again when the logs come.

## Sending a change

- One change a pull request, with why, what was measured (before and after,
  on the same replay) and the tests run.
- New behaviour behind a `VICTORY_*` switch, off by default, with a row in
  the Settings table of `nvidia/README.md` saying what was measured.
- Ideas taken from other forks: name the fork, the commit and its licence.
- By contributing you agree that your change is licensed under the
  repository's licence ([LICENSE](LICENSE)).
