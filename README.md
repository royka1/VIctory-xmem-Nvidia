# VIctory xmem for NVIDIA

[VIctory](https://github.com/Marvisak/VIctory) on Linux with an NVIDIA RTX
card, built on [VIctory-xmem](https://github.com/lobomfz/VIctory-xmem). The
title's memory is the card driver's own memory, shown at the title's own
addresses to the processor and to the card at once, the way the console shares
it, so nothing is copied back and forth every frame.

No game files in here. Bring your own dump.

## How it gets past the memory wall

The console has one memory; a PC has two, with PCIe in between. Almost every
other build keeps a copy of title memory for the card and keeps both in step
on the processor every frame. xmem removes that copy on AMD by patching the
open Mesa driver.

NVIDIA's Vulkan driver cannot be patched, but its kernel side is open and
Linux's memory tools work with it. With NVIDIA's open kernel modules the
driver's memory (RAM, and the card's own through resizable BAR) is exported as
a Linux dma-buf; a Vulkan layer (`nvidia/um-layer/`) maps it at the title's
addresses with `mremap` and binds the same pages into the card's view through
sparse buffers. Title memory is then not copied at all, and the layer copies
nothing. What remains is keeping a few copies the host makes of title data
(where the host needs another layout) in step: about 0.1 MB a frame, which
takes the processor 1-3 ms a frame, most of it finding what changed
(`copy_ms` and `copy_mb` in the play log; open world, 2026-12-06). xmem has
no path without this: it does not start without the layer. Windows has no
public way to put driver memory at an address of the title's choosing, which
is why this is Linux only. Details and measurements:
[nvidia/README.md](nvidia/README.md).

## Status (2026-12-04)

About 20-21 fps in the prologue and 16-17 fps in our heavy open world
replay at 2560x1440 (Series X profile, the title rendering 1706x960, ray
tracing off); 15-17 and 14-15 fps with ray tracing on; on the one machine
tested: Ryzen 7 5800X, 32 GB, RTX 4070 12 GB, Ubuntu 24.04, NVIDIA
615.71.09 with the open kernel modules. Ray tracing is off by default since
2026-12-04, as in other builds: the title's rays cost ~10 ms a frame here,
and a light estimate stands in for them (`VICTORY_BVH_BUILDER=1` turns them
on). The decal heaps' defragmentation runs, and small textures take 4 KiB
multiples instead of 64 KiB (about 1 GB more room for textures, a half to
three quarters fewer surfaces shown grey while their textures wait:
`VICTORY_POOL_SMALL=0` turns it off). All of the title's ~94,200 known
pipelines are made (warm of 2026-12-06: none refused by the host, one skipped
as hung), the ray-traced sun shadow pipelines too, since `run.sh` gives
NVIDIA's compiler 180 s a pipeline. With ray tracing off the structure
builder's dispatches are left out on purpose (below).

### Frame rate (2026-12-04)

Replays of the same recorded input (`VICTORY_INPUT_REPLAY`), RTX 4070 12 GB,
Ryzen 7 5800X, driver 615.71.09, output 2560x1440 from the title's 1706x960
(render scale 2/3, the default), frame generation off. Frames a second from
5-second samples, over the stretch each replay repeats (a replay drifts once
the frame rate changes where the player walks): the prologue (prison) 85-125 s
after the world is ready, the open world 12-60 s (its first seconds are the
replay's light start). The open world replay is our own heavy stress scene
(running along busy roads), heavier than the scenes builds usually report.

| Scene | Ray tracing | Median fps | 5 % low (5 s) | Frame time p95 | Runs |
|---|---|---|---|---|---|
| Prologue (prison) | off (default) | 20.1-21.4 | 17.7-18.2 | 55-57 ms | 2 |
| Prologue (prison) | on (`VICTORY_BVH_BUILDER=1`) | 15.6-17.1 | 13.0-15.8 | 63-77 ms | 2 |
| Prologue (prison) | off, `VICTORY_RENDER_SCALE=0.5` | 25.0-25.4 | 22.2-23.0 | 44-45 ms | 2 |
| Open world (heavy stress scene, our own replay) | off (default) | 16.3-17.0 | 14.9-15.5 | 64-67 ms | 3 |
| Open world (heavy stress scene) | on (`VICTORY_BVH_BUILDER=1`) | 14.2-14.9 | 12.1-14.0 | 72-83 ms | 3 |
| Open world (heavy stress scene) | off, `VICTORY_RENDER_SCALE=0.5` | 19.6-20.3 | 16.7-19.0 | 53-60 ms | 2 |

With ray tracing off the frame line counts ~170-400 dropped dispatches a
frame: those are the structure builder's, left out on purpose ("without rays,
per frame" in the log). `VICTORY_RENDER_SCALE=0.5` (1280x720 inside
2560x1440, ray tracing off) gives 17-24 % more frames a second with a
slightly softer picture (lettering, hair) and nothing else changed; it is an
option, the default stays 2/3. It makes no pipelines of its own since the
embedded samplers keep their places (d4ddd5f): its runs made the same
prepared pipelines from their blobs as the default's.

### PortWatch Lab settings

The [PortWatch Lab](https://portwatch-vi.xyz/lab/) compares
builds at one setting: the title rendering 2560x1440, output 3840x2160, no
frame generation. Here that is, in `run.conf`:

```sh
VICTORY_OUTPUT=3840x2160
KEEP_FREE=7168
# VICTORY_BVH_BUILDER=1    # ray tracing on
```

The render scale stays at its default (2/3: 2560x1440 inside 3840x2160);
this build has no frame generation. `KEEP_FREE=7168`: see "Known problems"
(the game's memory cap).

Measured 2026-12-05 on the machine above (RTX 4070 12 GB, driver 615.71.09),
replays of the same recorded input. Mean, lowest and highest are over the
5-second samples of the whole replay after the world is ready (samples with
a blank screen while the world fades in left out). The replays last 90 s
(open world) and 130 s (prologue), shorter than the Lab's 5 minutes.

| Scene | Ray tracing | Mean fps | Lowest (5 s) | Highest (5 s) | Card memory, of the driver's budget | Runs |
|---|---|---|---|---|---|---|
| Prologue (prison) | off | 6.6 | 1.9 | 13.8 | 100 % | 1 |
| Prologue (prison) | on | 5.2 | 1.5 | 12.7 | 100 % | 1 |
| Open world (heavy stress scene, our own replay) | off | 12.7-13.0 | 9.9-10.9 | 18.1-19.3 | 98 % | 2 |
| Open world (heavy stress scene) | on | 12.0 | 9.0 | 15.5 | 94 % | 1 |

**4K output does not hold on a 12 GB card in the prologue.** It runs at
12-14 fps for about a minute, then drops to 2-4 fps until the end, with ray
tracing off or on. At 3840x2160 the render targets take about 3.0 GB
(1.5 GB at 2560x1440), and the driver's budget for the game shrinks from
11.2 to 9.9 GB in the first minute while the game's use reaches 9.9 GB.
A smaller texture pool (`VICTORY_TEXTURE_POOL_MB=1024`) and
`VICTORY_POOL_SHRINK=1` did not change that (measured), nor did a lower
streaming budget (`VICTORY_STREAM_BUDGET_MB`) or coarser textures
(`VICTORY_TEXTURE_DETAIL`): nothing gives memory already in use back yet.
The open world stayed just under the budget. For
the Lab's setting a card with 16 GB or more is recommended; on 12 GB the
default output, 2560x1440, is what holds (the table above).

What the Lab's setting needs, in short: Linux (tested under X11) with
NVIDIA's open kernel modules; driver 615.71.09 (620.73.04 runs too, but the
player character's lips look wrong with it; avoid 620.70.x); 16 GB of VRAM
or more for 4K (12 GB for 2560x1440); Resizable BAR on; and patience the
first time: `play` prepares every pipeline from your dump first, which takes
hours. `./run.sh doctor` checks a machine against all of this.

## Tested on

One machine: Ryzen 7 5800X, 32 GB RAM, RTX 4070 12 GB (Ada), Linux Mint /
Ubuntu 24.04 base under X11 (Cinnamon), NVIDIA 615.71.09 (620.73.04 tried on
2026-12-03, see the lips below) with the open kernel modules, GE-Proton
11-15, 2560x1440. Nothing else has been run here yet.

`./run.sh doctor` checks a machine against this (driver, kernel modules,
Resizable BAR, Vulkan extensions, card, Proton, RAM, disk, desktop) and says
PASS, WARN or FAIL with why; `play` prints its warnings in short.

## Needs

- An NVIDIA RTX card with the open kernel modules, driver 620.73 or 615
  (both tested here: 620.73.04 and 615.71.09; 595 was reported to work on an
  RTX 3090). Avoid 620.70.x, untested here, which can freeze the desktop on
  failed GPU mappings:
  [NVIDIA PR #1542](https://github.com/NVIDIA/open-gpu-kernel-modules/pull/1542).
- Resizable BAR on (BIOS: Above 4G Decoding and Re-Size BAR).
- At least 12 GB of VRAM. Cards with 8 GB do not get to the world (reported):
  in the world the card holds ~8.6 GB here (RTX 4070 12 GB, driver budget
  ~10 GB): ~3 GB of title memory, the 1.5 GB texture pool, render targets,
  the ray tracing structures and vkd3d-proton's own. `run.sh doctor` fails
  below ~11 GB.
- To build: LLVM 19 or newer (clang-cl, lld-link, llvm-lib; versioned names
  such as `clang-cl-20` are found), the MinGW toolchain with widl, Rust
  (rustup), glslang, meson's needs; `setup.sh` names what is missing with the
  command that installs it on Debian/Ubuntu/Mint, Fedora and Arch.

## Known problems

- With ray tracing off (the default) some dark rooms fill with an
  orange-brown haze, e.g. the prison's common room: the light estimate that
  stands in for the rays lights the air there. `VICTORY_BVH_BUILDER=1` gives
  the ray-traced picture, at ~4-6 fps less.
- With driver 620.73 the player character's lips look pursed and pushed
  forward (not with 615.71.09); the cause is not found yet. It comes from
  the face network's programs (leaving them out gives a neutral mouth), and
  was not their translation's rounding of 16-bit floats, its forms for
  32-lane waves, nor the 16-bit typed buffer path, each tried on its own.
- Flickering menus, a black or garbled world on some machines (RTX 4090 and
  5080 with driver 620.73, reported in issue #1): title memory in RAM is the
  PC's cached memory, bound page by page into sparse buffers, for which the
  driver offers only card memory. Where the card may skip the processor's
  caches (PCIe "Enable No Snoop", Device Control bit 11) it can read stale
  data there. `run.sh doctor` reads the bit where `sudo` needs no password.
  To look by hand: `lspci -D -d 10de::0300` gives the card's address, then
  `sudo setpci -s <address> CAP_EXP+8.w` (0x0800 set: on). A tester's
  workaround, until the next boot: `sudo setpci -s <address>
  CAP_EXP+8.w=0000:0800` (`=0800:0800` puts it back). `VICTORY_UM_RAM_UNCACHED=1`
  (a diagnosis) keeps title memory in RAM uncached instead, which no
  snooping can make stale; the processor then reads it so slowly that the
  world did not load in 10 minutes here (RTX 4070), so it tells only
  whether the menus' flicker goes.
- Only Ada (RTX 40) is tested here. An RTX 3090 (Ampere) on driver 595 was
  reported to work (~14 fps over 40 minutes with ray tracing, the card the
  limit). Its world was black for the first 10-20 minutes before: NVIDIA's
  shader cache missed the large ray tracing pipelines every start (their
  embedded samplers' places differed from run to run), fixed since; see
  [nvidia/README.md](nvidia/README.md#shaders-and-pipelines).
- The game can end about a minute into the open world with no message (its
  log ends in "Terminated"): `run.sh` caps the game's memory at what is free
  when it starts, less `KEEP_FREE` (8 GB by default), and the open world
  needs about 18 GB inside that cap. With about 26 GB free at the start (a
  32 GB machine with a browser open) it no longer fits. `KEEP_FREE=7168` (in
  `run.conf` or on the command line), or fewer programs open, avoids it.
- On Cinnamon the desktop was reported to crash with the game in a window:
  `VICTORY_FULLSCREEN=1`.
- The very first run on a new NVIDIA shader cache (and the first after a
  translator change) misses objects for its first minutes while pipelines
  are made.
- Where Enter does not reach the account screen (key events to the window
  lost), `AUTO_ENTER=1` presses it through the game's stand-in pad instead
  (at set times until the world draws); by hand:
  `VICTORY_KEYS=25:Enter,30:Enter,35:Enter,45:Enter,60:Enter,75:Enter,90:Enter`.
- `setup.sh` asks for Microsoft's license for the Windows SDK; without a
  terminal, read it and run it again with `ACCEPT_MS_LICENSE=1`.

## Run

```sh
./setup.sh
echo 'GAME=/path/to/your/dump' > run.conf
./run.sh shaders
./run.sh play
```

`setup.sh` fetches and builds vkd3d-proton, the NVIDIA layer, a wineserver for
your Wine, the Windows SDK and VIctory itself. It names any tool it misses.
Saves, caches and logs stay in `local/`.

The first `play` prepares every pipeline from your dump before the game opens:
on NVIDIA this takes hours the first time. If you interrupt it, run `play`
again and it resumes. Close the game through its window rather than killing
it, so the driver keeps its shader cache.

Settings go after the mode, or in `run.conf`:

| Setting | Effect |
|---------|--------|
| `CONSOLE=series-s` | Series S profile |
| `VICTORY_OUTPUT=2560x1440` | Render size |
| `VICTORY_FULLSCREEN=1` | Borderless full screen |
| `VICTORY_FULLSCREEN_RES=2560x1440` | Its size, if not the screen's |
| `VICTORY_BVH_BUILDER=1` | Ray tracing on (off by default: ~4-6 fps more without it; a light estimate stands in) |
| `VICTORY_RENDER_SCALE=0.5` | The title's render scale (2/3 by default): 0.5 is 1280x720 inside 2560x1440, 17-24 % more frames a second with ray tracing off, a slightly softer picture ([nvidia/README.md](nvidia/README.md)) |
| `VICTORY_SKIP_BINK=1` | Skip the title's movies that play once (logos, intro); `all` skips the looping menu backgrounds too (they stay dark). Off by default |
| `MUTE=1` | No sound |
| `AUTO_ENTER=1` | Pass the account screen by itself (Enter through the stand-in pad until the world draws; `AUTO_ENTER=xtest`: X11 key events to the window, as before) |
| `VICTORY_RANGE_ALLOCATOR_FIX=0` | Leave the title's range allocator as it is. By default two load-time patches from upstream #466 fix a race in it that hangs long sessions until the title's watchdog ends them; each patch checks the bytes it changes first. Our four crashes of 2026-12-01 end at the same watchdog place, but that they came from this race is not proven |
| `VICTORY_STREAM_BUDGET_MB=<MB>` | Lower the title's streaming budget (6,236 MB, sized for a console) to this many MB right after its pager's init, and its ten category budgets in the same ratio, so the title streams less into a smaller card. Off by default; only lowers; `0` only reports. While set, the title's use of the pool, its peak and budget are logged every 10 s. After larp's `--stream-budget`. Not shown to help: in the prologue it changed neither the frame rate nor how full the card got (measured at 2560x1440 and 3840x2160); below the title's steady use (about 2.7 GB) textures pop in. |
| `VICTORY_TEXTURE_DETAIL=1` or `2` | Ask every streamed texture for one or two mip levels coarser than the title would, at every distance (the title's band choice replaced), so streamed textures take less of the card. Off (0) by default. After larp's texture detail option. Not shown to help: textures come out coarser, but the room they free stays inside the texture blocks and the card fills as before (measured at 3840x2160). |

The NVIDIA settings are in [nvidia/README.md](nvidia/README.md#settings).

With `VICTORY_NATIVE_GRAPHICS=1`, native 0x1c8 pipelines cache variants by
bound target formats, depth, sample count and topology. The NGG translator
accepts fixed, directly drawn procedural triangles with a three-vertex,
one-primitive allocation and literal connectivity (0, 1, 2).

To compare raw SRV load reuse across branches, use `VICTORY_SHADER_OPT=63`
for the default passes and `VICTORY_SHADER_OPT=191` to add the experimental
pass. The shader cache keys include this setting. Compare the same capture
with warm pipelines and check both the resulting image and GPU frame time.

## Patches

`patches/` holds what changes in vkd3d-proton and Wine (and Mesa, for the AMD
path this came from). Edit under `deps/<name>`, rebuild with
`./setup.sh <name>`, save with `tools/patch.sh <name>`.

## Credits

This is a re-upload: the previous account got nuked. The earlier repository was CrumblePaste/VIctory-xmem-nvidia.

[VIctory-xmem](https://github.com/lobomfz/VIctory-xmem) by lobomfz, the
unified memory this builds on;
[victory-linux-nvidia](https://github.com/dfmbrollins/victory-linux-nvidia) by
dfmbrollins, for pair meetings and other NVIDIA fixes;
[VIctory](https://github.com/Marvisak/VIctory) by Marvisak and contributors,
through [avatarmanz](https://github.com/avatarmanz/VIctory-7900XTX),
[fxceless](https://github.com/fxceless/victory-fork),
[DexNom](https://github.com/DexNom/VIctory),
[Belobug](https://github.com/Belobug/VIctory-Belobug-AMD),
[FQY55kai](https://github.com/FQY55kai/ZJOU-VICTORY),
[myokex](https://github.com/myokex/victory-amd),
[triippywhale](https://github.com/triippywhale/VIctory-7900XTX),
[trustno1-coder](https://github.com/trustno1-coder/VIctory-NVIDIA),
[PastiiJay](https://github.com/PastiiJay/klbf-lab), Geckomacabre,
cxy0072019-sketch and gassy.

## Contributing

Problem reports need `./run.sh doctor` and the play log; how to report and
send changes: [CONTRIBUTING.md](CONTRIBUTING.md). Rules for agents (and
people) changing the code: [AGENTS.md](AGENTS.md). Work in progress: the
[open issues](https://github.com/CrumbleCode/VIctory-xmem-Nvidia/issues).

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
