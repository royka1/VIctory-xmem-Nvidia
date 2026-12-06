# Rules for agents

For AI agents (and people) changing this repository. The work is tracked in
the issue tracker (one issue per problem); the repository's owner decides
what is taken, and agents report to them.

## Never in the repository

- **No names of the game, its characters, places or engine**, in code,
  comments, commits, docs or branch names. The title is "the title". Its
  programs are named by their 16-digit shader hash, never by the names in
  its shader containers. Before every push:
  `git grep -i -E '<the names you know>'` over what you add.
- **No game data**: dumps, shader containers, captured structures, saves,
  screenshots of the game in the tree. Logs and tools outside the repo
  (`local/` is a link out of it and ignored).
- No secrets, no personal paths or e-mail addresses.

## Before you run anything on the card

- **One game at a time.** `pgrep -f 'victory\.exe (run|warm)'` must print
  nothing before a `play`, a `warm` or a GPU test; two at once hung the
  machine (the card's BAR). Mind `pgrep -f` matching its own command line.
- **After every run or GPU test, read the kernel log**:
  `journalctl -k --since '-15 min' | grep -E 'NVRM|Xid|kmemsys'`. At the
  first such line, run nothing more on the card and tell the owner.
- No system settings (sysfs, `setpci`, driver options, kernel parameters)
  without the owner's word.
- `KEEP_FREE=7168` on a 32 GB machine: the default cap ends the game in the
  open world.
- `run.sh` clears `VICTORY_*` from the environment: give settings after the
  mode (`./run.sh play VICTORY_X=1`) and check the setting's own log line.
- Do not edit a script while it runs (bash reads it as it goes).
- A replay's first run after an update whose translations differ makes every
  pipeline first (~13 min, more without the driver's cache): give it time.

## Changing things

- Look first (15-30 min) for an existing fix: other forks, upstream
  VIctory/VIctory-xmem, vkd3d-proton, NVIDIA's forums. Say where an idea
  came from in the commit (fork, commit, licence).
- Upstream is taken commit by commit, never merged whole: much of it is for
  AMD's driver. A change that blacks the picture on NVIDIA is not taken.
- New behaviour comes behind a `VICTORY_*` switch, **off by default**, until
  measured. Then a row in the Settings table of `nvidia/README.md`: what it
  does and what was measured, gain or none.
- Measure with replays of recorded input (`VICTORY_INPUT_REPLAY`): short
  runs for frame rate, an A/B on one build with only the switch changed;
  long runs only to look for decline over time, memory growth or hangs, and
  say why. Check every change on screenshots, not on numbers alone; a
  replay drifts, so compare the same stretch and several shots.
- Build with `./build.sh`; tests run under Wine (see `nvidia/README.md`,
  "Testing the layer alone", and the test runner's `WINEDLLOVERRIDES`).
  Name the tests that fail on `main` as well, so new failures stand out.
- Do not run `cargo fmt` over the workspace: the tree is not formatted as a
  whole, and it rewrites files you did not touch. Format only what you add
  (`rustfmt` on that file).
- Commits: one change each, what and why, with the measurements and the
  tests run. Agents end theirs with a `Co-Authored-By:` line naming the
  model. Push only after review by the owner.

## Reporting

Say what was done, what was measured (numbers, with the runs' names), what
was not done and why, and what failed. A run that was cut short, a test
skipped, a hypothesis not confirmed: say so.
