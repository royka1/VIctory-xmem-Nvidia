# VIctory xmem on NVIDIA

On AMD, xmem's unified memory is a patch to RADV (`patches/mesa.patch`): the
card driver shows its memory at the title's own addresses, to the processor
and to the card at once, through `VkMemoryAliasInfoRADV`. NVIDIA's driver
cannot be patched, so `um-layer/` is a Vulkan layer that gives `crate::um`
the same calls with what the driver already has. Nothing in Mesa is built.

## How the layer does it

| RADV patch | NVIDIA layer |
|---|---|
| A pool is a BO, exported as a dma-buf | A pool is a `VkDeviceMemory` of victory's own device, exported as a dma-buf |
| `mmap` of the dma-buf at the title's address | RAM pools: NVIDIA maps a dma-buf whole only (offset 0), so the buffer is mapped and the piece moved to the title's address with `mremap`. Card (VRAM) pools: a second handle on the memory (opaque fd), mapped by the driver over just that piece and the piece moved; the handle stays while the place does, and is reused after |
| A GPU VA arena kept equal to the title's space with `AMDGPU_VA_OP_REPLACE` | The buffer vkd3d-proton makes for `OpenExistingHeapFromAddress1` is made sparse; its 64 KiB pages are bound to the pools (imported into vkd3d's device from the same dma-buf) |
| Page tables written before each submission | Binds go out on a queue of the layer's own before vkd3d's next submission, which waits for them on a timeline semaphore |
| `keep`: unmaps leave the card's view as it was; `HIDDEN` maps are shown when revealed | The same |

What was measured on an RTX 4070, drivers 580 and 615 (`nvidia/um-layer/test_layer.c`
checks all of it; on 620.73.04 too: 0 failures, and over its first day of
warms and some twenty play runs, shutdowns included, the kernel log held no
NVRM or Xid line past the module's own at load):

- A dma-buf of any memory type maps more than once and stays one memory with
  the card's writes; a piece of a mapping moves elsewhere with `mremap`.
- RAM (`HOST_CACHED`) mapped this way is cached (18 GB/s reads, as `malloc`);
  the card's BAR is write-combined (8 GB/s writes), as on AMD.
- Sparse buffers report only device-local memory as bindable, but the driver
  binds RAM (allocated or host-imported) into them and the card reads and
  writes it. The layer relies on that.
- A bind costs ~25–40 µs; contiguous pages go in one bind.
- With resizable BAR on (615), a dma-buf mapping of card memory shows the wrong
  pages past the first physically contiguous run (from ~1.4 MiB into a 16 MiB
  allocation); `vkMapMemory`'s mapping is right, and a piece moved out of it stays
  right while that mapping stands (it is revoked at `vkUnmapMemory`). Hence the
  per-place handles. Making one costs ~2.7 ms; RAM is unaffected.
- The card's own view (sparse binds of dma-buf or opaque-fd imports) is right
  for both kinds of memory.
- NVIDIA's descriptor heaps hold 2^20 descriptors (`maxResourceHeapSize` 32 MiB
  of 32-byte descriptors): host view heaps get 1,041,451 views instead of 2^21,
  and `crate::records` sizes its views-by-record slots to what is left.
- Ubuntu 24.04's Vulkan loader (1.3.275) gives a layer no `vkMapMemory2`; the
  layer maps with `vkMapMemory` then (Wine called the missing pointer and
  crashed in `vkMapMemory`).

- Wine's winevulkan takes the host-allocation handle type off the buffer
  vkd3d-proton makes for `OpenExistingHeapFromAddress1`, so the layer makes
  every buffer of 1 GiB or more on that device sparse (the windows are 3.75 GiB);
  one bound to real memory is bound whole.

In the game (RTX 4070, driver 615, resizable BAR, ~2.5 minutes from start into
the first scenes, pipelines made at first use):

- 3,053 MB of title memory in the card's memory, 8,986 MB in RAM, 30 pools shown
  at ~50,000 places; 1,694 title buffers and windows read and written in place.
- Binds: 247,000 pages in 840 calls, 0.9 s in all, most of it the first flush
  (79,100 pages, 232 ms). 2,358 of 63,883 submissions (3.7 %) found binds not yet
  done and waited for them.
- No page split between two pools and none unaligned, at 65,000 places.
- Frame times were not measured: pipelines made at first use dominate them.

The card's view is kept in 64 KiB pages where RADV keeps 4 KiB ones: a page the
title fills from two pools at offsets that do not line up shows the larger
part (counted as `split`/`unaligned` in the layer's log line).

## What it needs

- The NVIDIA driver with `VK_EXT_descriptor_heap` (590 or later; 615 tested):
  without it vkd3d-proton gives view heaps of exactly 1,000,000.
- Resizable BAR on (BIOS: Above 4G Decoding and Re-Size BAR), for title memory
  in the card's own memory. Without it, title memory stays in RAM and the card
  reads it over PCIe.

## Shaders and pipelines

NVIDIA runs waves of 32 lanes, the console 64. A console wave is then two host
waves, which meet where they exchange lane masks and lane values and around
shared memory. Where those places sit inside branches that only some lanes
take, a group barrier cannot stand (the threads that went the other way never
come), so 60 compute programs kept waves of 64, which the host refuses
(`Required WaveSize range [64, 64]`): their dispatches were left out of every
frame, ~25 a frame. Among them the shadow masks (hair's too: dark squares on
heads), the reflections' tiles and denoising, the ray-traced sun shadows' tiles,
tree culling, the face network (65 programs), water volumes, particles
and lens flares.

Now, last of all, such a program has those branches taken by the whole wave,
and the two host waves of each console wave meet only each other: each wave's
first lane adds one to a counter in shared memory and the wave waits until its
partner has too, with a bound, so a pair that never met would cost that
dispatch its result rather than hang the card (the group-barrier form of this
did: runs 121-124). This is dfmbrollins/victory-linux-nvidia's "pair
meetings". Of the 63 pipelines left out before, 59 were made then; one
program still needed waves of 64, and three ray-traced sun shadow pipelines
took NVIDIA's compiler over the 45 s `warm` allowed
(`VICTORY_WARM_LONGEST_S`, 180 on NVIDIA since). The full warm of 2026-12-06
made all ~94,200 known pipelines with none refused by the host (one skipped
as hung). `VICTORY_PAIR_MEET=0` turns it off (clear
the shader cache then: it is not part of its key).

Two of the programs that run now, the decal heaps' defragmenters
(02384a60fda6f2d0 and 22338086ea4c5364), took 15-21 ms of the card's time a
frame (`VICTORY_RT_STAMPS=1`, diagnostics build): the window scene of the
prologue ran at 12.5 frames a second with them and at 16-17 without, where it
ran before. They were left out on NVIDIA (`VICTORY_LEAVE_OUT`), as the other
NVIDIA forks leave them out; they never ran here before either. Since
2026-12-04 they run as two console lanes a thread (`emit::two_lanes_a_thread`),
give the console's result on the reference heaps and cost next to nothing
(open world 14.8 frames a second with them, 14.4 without), so they run by
default; `VICTORY_LEAVE_OUT=02384a60fda6f2d0,22338086ea4c5364` leaves them out. A program
dispatched indirectly was not left out before (now it is): with the other
fork's list (also heat haze and the water's tiled volumetrics), the water's
volumetrics for local lights (6f225b641c5b0708) still ran, 2.6 ms a frame
indoors.

Where the card's time goes, standing indoors in the open world
(`VICTORY_PASS_STAMPS=1`, diagnostics build: stamps at the title's barriers,
where the card waits anyway, so the work overlaps as it does in a plain run;
a pass is the work between two barriers, named by its first pipeline):
35-40 ms a frame in ~740 passes, none of them large. The costliest, per frame:

| ms | count | pass (first pipeline) |
|---:|---:|---|
| 2.0 | 27 | meshlet culling, paraboloid shadows (764ca63daec9c616) |
| 1.5 | 12 | meshlet culling (3b471c122be79b3e) |
| 1.5 | 1 | shadow masks, hair (0a5ecfee6b79e13b) |
| 1.3 | 1 | screen probes' temporal resolve, caustics (34fb51b8a0312e82 or 2bed88a03a2f5558) |
| 1.3 | 2 | prop culling (17af15c4015cb4b6) |
| 1.2 | 1 | final gather (one of 16 programs) |
| 1.2 | 1 | tiled lighting (a vertex program, one of 6) |
| 0.9 | 17 | depth, skinned (f0c7efd2aceb2aaa or ff953f5f3781ceda) |
| 0.8 | 3 | ray binning of the traced visibility buffer (one of 4) |
| 0.8 | 1 | material masks (f0c91b4d2578f5bf) |

Stamps around every draw and dispatch instead (`VICTORY_RT_STAMPS=1
VICTORY_DRAW_STAMPS=1`) make the card stop between them: 123 ms a frame in
all, with the G-buffer and cascade shadow mesh programs (the title's vertex
programs, as wave64 mesh programs of 128 lanes) on top, which the passes
above do not bear out.

NVIDIA makes pipelines far more slowly than
RADV (median 0.4 s, p90 10 s): `warm` prepares the title's ~94,000 for hours
the first time. `VICTORY_PREPARE=0` starts without preparing.

After an update whose translations differ (a change to the emitter, for one),
every pipeline is made again once, the first time that build starts: on
2026-12-06 the ~94,200 took 767 s (~13 min) at the start of the first play
run, before the world, with the driver's warm cache on disk (`local/nvidia-
shaders-warm`); with an empty one the same warm took 56 min. Later runs of
that build start as before. A replay script that waits for the world gives up
after 10 minutes (`tape-replay.py`, `WORLD_WAIT`): give the first run after
an update more. In that first run (open world) the player's clothes were black
throughout; the next two runs of the same build were right. Seen once, not
explained.

What a prepared pipeline holds is NVIDIA's own pipeline cache data, and what
became of it (RTX 4070, driver 615):

- vkd3d-proton dropped the driver's data when a pipeline was made from its blob,
  so a pipeline the driver compiled anyway was compiled again every run.
  `patches/vkd3d.patch` keeps the data when the driver compiled (it holds more
  than the blob gave it), and `play` saves such blobs again: graphics pipelines
  then come from their blobs in ~20 ms.
- The requests are the same in `warm` and `play`, byte for byte (shaders,
  descriptor mappings, all state: `VICTORY_UM_PIPEDUMP`).
- Some 600 compute pipelines (1-18 s each, ~2,200 s in all) are compiled
  again in every process: the driver makes them from its cache data in no time
  within one process, but not in the next, even from the data of that one
  pipeline alone (`VICTORY_UM_PIPECHECK=3`). They are not saved again (that
  only added each making to the blob, up to 6 MB a blob). What does change it
  is the driver's own cache on disk: the shared `~/.cache/nvidia`, grown to
  9 GB through warms, gave hardly any back (590 ms a compute pipeline on
  average, every run), while a cache of the game's own
  (`local/nvidia-shaders`, `__GL_SHADER_DISK_CACHE_PATH`) gave them back from
  its second run: 164 ms, then 19 ms in the open world, 253 ms in the
  prologue. Its first run makes them all, with passes missing meanwhile.
  It must hold the play runs' pipelines alone: after two runs of the
  diagnostics build (whose translations differ) had gone into it, the same
  release runs took 984 and then 1,491 ms a compute pipeline, worse than an
  empty cache's first run (114 ms; then 19.7 and 12.1 ms, 21.5-21.9 frames a
  second). So `run.sh` gives `warm` and `shaders` a folder each
  (`local/nvidia-shaders-<mode>`), and `play` with another build than the
  release one none: the diagnostics build's compute pipelines took 106 ms
  each without the driver's cache on disk, ~1,500 ms with one (its own new
  one, or the mixed one). Other settings that change the pipelines do the
  same: two runs at `VICTORY_RENDER_SCALE=0.5` and one at 0.6667 left the
  cache's index at 6,100 entries (3,700 before), and the next run at the
  default scale took 930 ms a compute pipeline (20.1 frames a second, the
  picture right). A cache that has gone slow can be moved aside: the next
  runs fill a new one. The very first run on a new cache misses objects for
  its first minutes (draws dropped while their pipelines are made: a stove
  missing from a kitchen, ~8,000 draws a frame dropped against ~2,000), and
  its frame rate is not to be compared.

  A copy of a good cache put back before every run (`VICTORY_NV_GOLDEN=1`,
  from `local/nvidia-shaders-golden`) helped some runs and not others: the
  cause was elsewhere.

  **The cause: the places of embedded samplers.** vkd3d-proton gives a root
  signature's static samplers to the driver as embedded samplers of the
  descriptor heap (`VK_EXT_descriptor_heap`, `pEmbeddedSampler` in a
  pipeline's descriptor mapping). NVIDIA gives each new one the next place
  in its reserved range of the sampler heap when a pipeline with it is made,
  and the pipeline's key holds the places: its cache entry on disk and its
  pipeline binary (`VK_KHR_pipeline_binary`, `vkGetPipelineKeyKHR`) go by
  that key. The workers make pipelines in another order every run, so the
  places, and the keys of pipelines with static samplers, differed every run
  although the requests were the same byte for byte (SPIR-V, mappings,
  embedded samplers' descriptions; `VICTORY_UM_PIPEDUMP`). Key by key over two
  runs: 838 of 838 compute pipelines without embedded samplers kept their
  key, those with one 341 of 362, with five or more none; and none of the 116
  that took a second or more (the ray tracing material resolves, 1004
  programs, one per material, 18-28 s each on NVIDIA, which is why the
  street was slow and indoors not). The same was found on Windows with
  NVIDIA's D3D12 driver (the mandy project's `pipeline/places.rs`).

  So the layer lists the embedded samplers it sees in the order first seen
  (`local/sampler-places.txt`, set by `run.sh` as `VICTORY_UM_SAMPLER_PLACES`),
  and on a new device makes a small compute pipeline for each listed one, in
  that order, before any other, and keeps it: every run then gives every
  listed sampler the same place. Walking along the street (four minutes,
  the same cache): compute pipelines 938 ms each on average and 158 of a
  second or more (1,799 s of compiling) without, 11.5 ms and none (~130 s)
  with, two runs. A sampler first seen in a run gets its place only from the
  next one.

`VICTORY_RENDER_SCALE` (the title's own upscaler; 2/3 by default) is a small
gain on NVIDIA now that its pipelines come from the cache: the street, four
minutes, a fill run then a measured one, each scale with a shader cache of
its own (a copy of the play cache, so that the play cache keeps the default
scale's pipelines alone):

| Scale | Inside 2560x1440 | Frames a second | 5 % low | Card heap, most |
|---|---|---|---|---|
| 2/3 (default) | 1706x960 | 16.5 | 14.6 | 8.69 GB |
| 0.58 | 1484x835 | 17.5, 17.4 | 16.0, 15.3 | 8.60 GB |
| 0.5 | 1280x720 | 17.2, 18.6 | 15.3, 15.5 | 8.35 GB |

On 2026-12-04, ray tracing off (now the default), the same way on the two
replays of the frame-rate table (README), a fill run and a measured one at
0.5 each: the open world 19.6-20.3 frames a second over 12-60 s against
16.3-17.0 at 2/3, the prison 25.0-25.4 over 85-125 s against 20.1-21.4. The
card is still 98-99 % busy at 0.5: the passes that do not scale with the
pixels (the commands and the ~670 barriers that each wait for the card to
drain) hold the rest of the frame. No pipelines were made that the default
scale does not make: the prepared pipelines came from their blobs as at 2/3
(5,120, 34 ms each).

The picture is softer at 0.5 and otherwise right (no black frames, no
garbage). Before the embedded samplers' places (above) the same scale ran
at 13-14 frames a second with the picture black for minutes, ~1,900 compute
pipelines being made anew at ~1.3-1.4 s each. The frame is little held by
its pixels: ray tracing (~13 ms) and the commands and barriers are.

So the first minutes of a run can have those being made, and frames do not
wait for them as they do on AMD:

- a frame's dispatches wait 100 ms in all for their pipelines (8 s on AMD),
  its draws 50 ms (500 ms on AMD); with AMD's, the world ran at 0.2 frames a
  second for its first ~5 minutes, and at ~2 for minutes more;
- a dispatch whose pipeline a frame waited out is not waited for again
  until it is made: frames that waited 100 ms each for one seconds from done
  held some runs at 7 frames a second throughout;
- the workers run at idle priority (nice 19), below the title's threads;
- pipelines whose latest making took a second or more never take the last 3
  workers, which are kept for those draws wait for;
- a dispatch or draw without its pipeline is left out of that frame.

The world then runs at 15-18 frames a second from ~30 s after the menu
(2560x1440), with things missing for a frame here and there
while the compute pipelines are made.

## Memory on a 12 GB card

Within two minutes of the world the card was full (RTX 4070, driver 615, the
layer's memory line, `VICTORY_UM_LOG=1`): 3,053 MB of title memory, 5,276 MB
of vkd3d-proton's blocks (3,712 MB of them the texture pool, 58 blocks of
64 MB, of which some 1.8 GB were holes between textures in use), 1,630 MB of
render targets and other images of their own, and the driver's. No block of
the pool was ever given back: one goes only when every texture in it has.

NVIDIA's budget (`VK_EXT_memory_budget`) is what is in use plus what is free,
so it falls as use grows. Once the card was full, the driver made room for
anything new by moving memory of ours out to RAM, ~100 MB at a time (the card's
heap less by as much as the RAM heap more, right after a new render target):
memory the card writes every frame, as from then on it wrote 2-7 GB/s over
PCIe instead of ~0.5, drew 75 W instead of 115, and the frame rate fell within
seconds from 16-18 to 5-7, for good. That came 11 to 50 minutes into the
world, with the ray tracing builder or without.

So on NVIDIA the texture pool has at most 1,536 MB (`VICTORY_TEXTURE_POOL_MB`);
past it a texture is an allocation of its own, which comes back when it is let
go. The card then held 9,514 MB with 300-350 MB of the budget free (700 MB of
the card), and the world ran at 17-19 frames a second for the hour it was
measured. The texture panel showed 2.2 GB of textures where it showed 4.3, and
nothing missing to be seen.

A lower budget alone (`VICTORY_VRAM_BUDGET_MB=9728`) changed nothing: the pool
still grew to 60 blocks while the world loaded.

"Nothing missing" held for that scene, not for a busy street: there ~19,000
textures wait for room (the panel's texture queue), and a slot whose texture
waits showed what it showed before, null for a new one. Decals drawn from such
a slot (peeled paint on a wall) were black patches for the first five minutes
or so, until room came. Now a slot held back for want of room that shows
nothing of its texture yet shows the neutral texture meanwhile
(`VICTORY_HELD_NEUTRAL=0`: as before). With it the same wall was right from
the first minute (pool 1,536 MB, two runs); a pool of 2,560 MB did that too
(two runs, 17-21 frames a second, 0.5 GB more of the card), but has not been
run for an hour yet, so 1,536 stays the default.

### Local memory per pipeline (2026-12-06): not where the driver's gigabyte goes

The driver's own card memory grows from ~1.2 GB to ~2.2 GB in most open-world
runs, and the reflection programs' code tables (arrays of constants, ~9 KB a
thread in their translation) were taken for local memory, which the driver
keeps for a whole card of threads. Measured: a Vulkan layer outside the repo
asked the driver for every compute pipeline's statistics
(`VK_KHR_pipeline_executable_properties`, its "Local Memory Size", of which
only the low 32 bits hold the size on driver 615) while `warm` made all
~94,200 pipelines again in a copy of the cache. Of 31,594 compute pipelines
(2,644 different programs), 480 use local memory at all, all but three at
512 bytes a thread or less, the most 768 bytes (a program at 255 registers):
for 46 SMs of 1,536 threads, ~52 MB. No pipeline keeps its tables there, so
local memory does not explain the gigabyte (graphics pipelines were not
measured).

### Small textures at 4 KiB (on by default on NVIDIA; `VICTORY_POOL_SMALL=0` turns it off)

Every texture in the pool lies at a multiple of 64 KiB, so a 128x128 BC1
texture of 13 KB takes 64 KB. With `VICTORY_POOL_SMALL=1` a texture whose top
level is 64 KiB at most lies at a multiple of 4 KiB, where that takes less
(upstream had it until 2773fdf). NVIDIA 615 on an RTX 4070 asks 1 KiB of such
textures (BC1-BC7, RGBA8, RGBA16F, 16x16 to 256x256, with their levels or
one), so vkd3d gives 4 KiB without padding. Such textures get blocks of their
own (from SandBar f590af8b: there a small texture in the same 64 KiB as a wide
one went wrong; `VICTORY_POOL_SMALL_APART=0` mixes them); one with no room in
those goes to a 64 KiB multiple. The texture-blocks line counts them.

The same replays, switch off against on (the open-world tape, 170 s, and the
prison tape, 210 s): about 21,000 small textures took 375-391 MB instead of
1,370-1,410 MB, so 1.0 GB more room; slots shown neutral fell from 181,000
to 49,000 (open world) and from 163,000 to 79,000 (prison); the prison no
longer ran past 92 % of the budget; frame rates the same (median 14 against
13.8, prison 16.4 against 16.1), the slowest 5 % of 5-second windows a little
faster; the driver's own memory the same. Nothing seen wrong in trees, walls,
faces, signs and road markings. Black road reflectors and drain covers show
with the switch off too. On by default on NVIDIA since 2026-12-04;
`VICTORY_POOL_SMALL=0` puts every texture at 64 KiB multiples again.

### The fullest block first (`VICTORY_POOL_FULLEST=1`, off)

A texture is cut from the first block with room, by index. With
`VICTORY_POOL_FULLEST=1` it is cut from the block of its kind that keeps the
most (from TrustNo1/Darner, where it is on), so that sparse blocks empty and
go back. The texture-blocks line counts, as they are now, the small textures
at 64 KiB for want of a block of their kind and the free space in blocks that
hold something.

Measured on the same tapes (2026-12-04): with the switch off, few small
textures at 64 KiB for want of a block (at most 40 MB more than at 4 KiB in
the open world, 125 MB in the prison) and free space in blocks that hold
something (medians 110 and 350 MB, at most 450 MB); the pool stays at its 24
blocks (1,536 MB) and gives no block back. With it on the free space was a little lower in two runs and
higher in a third, no block came back in any, and more slots stayed neutral
at the end (open world 47,000 against 85,000, prison 74,000 against
85,000-89,000). Off by default.

### Fewer blocks while the card is past its budget (`VICTORY_POOL_SHRINK=1`, off)

In some prison replays the driver's own use of the card grew by about 512 MB in
one step (cause not found; it is inside the driver). The pool keeps its 24
blocks, so the card was then past its budget and the frame rate fell to 3 fps.
With `VICTORY_POOL_SHRINK=1` the pool's most blocks come down when the card has
been past 99 % of its budget for 5 s (to 97 %, again every 5 s, at most half),
blocks past that are emptied and given back, and one block a minute comes back
after 60 s under 95 %.

A test switch makes that step on purpose: `VICTORY_TEST_HOLD_MB=<MB>` holds a
buffer of the card's memory `VICTORY_TEST_HOLD_S` seconds (60) after the world
is there, and `VICTORY_TEST_HOLD_FOR_S` seconds later gives it back (without
it: held to the end).

Measured on the prison tape (2026-12-05, RTX 4070, driver 615.71.09):
512 MB held to the end without the switch dropped to 4.2 and 2.5 fps for
about 10 s, then ran at about 20, and left the driver timing out at the game's
exit (a reboot was needed). 256 and 384 MB, given back after 45 s, with the
switch off and on: no drop at all (17-20 fps while held, as before it), the
card's use as `nvidia-smi` counts it stopped at about 11.7 GiB, the switch
never acted, no block went back, the kernel log stayed clean. So the switch is
not shown to help; it stays off until a replay with the driver's real step
runs with it.

### Tiny copies instead of grey (`VICTORY_NO_NEUTRAL=1`, opt-in)

The neutral texture is grey 0x80, which lit surfaces turn white: grey faces,
arms and shirts while their textures wait for room. With
`VICTORY_NO_NEUTRAL=1` such a slot shows, from a frame later, a tiny copy
of its own texture: its level of at most 16 texels a side, detiled on the
CPU from title memory. That is the right colours at low detail, until the
texture itself is shown. The idea and the format and view checks are
Darner's `noneutral.rs` (which they also keep off by default; their notes
give no reason beyond a start-up device loss with a stand-in view in a
typeless format, which the checks here prevent). It is fitted to this host:

- Darner writes each tiny copy into a texture in CPU-written memory. Through
  vkd3d-proton on NVIDIA such a texture takes 3.5-5.3 ms to make (one on the
  card: 1-5 us), and its bytes reach the card only by a copy at the next
  submission. Here a tiny copy is a texture on the card, filled by one copy
  list a frame on a copy queue of its own. It goes into its slot only once
  that queue's fence says the copy has run, because lists still running read
  the slot by index.
- They are made on a thread of their own, at most 64 a frame and for at most
  2 ms of CPU time a frame. The thread that records the frame's lists only
  takes the asks and writes the finished slots.
- A texture without a level that small (one level only: 1024x1024 or
  screen-sized) gets none. Reading its whole level took 20-44 ms.
- Memory is read a frame after the slot was given the neutral texture, not
  while the title may still be writing it.

QUICK street runs (620.73, 2026-12-03): off, on, and on again after the
recording thread stopped waiting for the copy thread's lock (it had waited
up to 20 ms in a frame; then 2.4-4.7 ms at most):

| | off | on | on, last build |
| --- | --- | --- | --- |
| fps at the 4 shots | 21.8 / 19.2 / 17.1 / 16.8 | 21.5 / 19.0 / 17.0 / 16.0 | 22.9 / 22.0 / 18.5 / 19.1 |
| frames of 80 ms or more in the world | 65 | 68 | 45 |
| slots given a tiny copy instead of grey | - | 18,096 | 17,960 |

On its thread one tiny copy took 36-42 us on average (p50 at most 4 us,
p99 at most 32 us). No view was refused, the pictures were clean, and the
kernel log was clean. A line
in the log every 600 frames (`no neutral:`) says what was done and what it
cost.

Off by default until an hour-long run.

`run.sh` leaves the title's ray tracing off since 2026-12-04
(`VICTORY_BVH_BUILDER=1` turns it on); with it on, its structures are built
in title memory (`VICTORY_BVH_IN_PLACE=1`). The memory panel's "RT" is render
targets.

### Ray tracing off by default (2026-12-04)

The title's rays cost ~10 ms a frame on the RTX 4070. Without them a light
estimate (`crates/victory-gpu/src/ambient.rs`, `VICTORY_AMBIENT`, 0.8 by
default) stands in for the ray-traced light after each of the title's
lighting programs. With the frame line the log says, per role, how often it
ran ("light stand-in per frame"); in the open-world and prison replays it ran
every frame for all seven roles. The structure builder's dispatches are left
out on purpose ("without rays, per frame": ~170-285 a frame in the open
world, ~400 in the prison); no pipeline is made in play for it.

Replays (see the frame rate table in README.md): open world 21.6-23.5 fps
without rays against 15.2-17.8 with them, prison 20.1-21.4 against 15.6-17.1.
Outdoors the picture is not darker without rays (the darkest 30 % of the
image a little lighter), faces and clothes look right. Known: an orange-brown
haze in some dark rooms (the prison's common room). The air's cap
(`VICTORY_AMBIENT_AIR` 1, 0.5, 0.02) barely changes it, so it is not the
capped air volume; not solved yet.

- `VICTORY_AMBIENT_B=<share>[,<most>[,<air>]]` with `VICTORY_AB=<s>,VICTORY_AMBIENT_B`:
  the estimate's other side in an A/B, to compare both in one scene.
- `VICTORY_SKIP_RT_SKINNING=1` (off): leaves out the six skinning programs
  that only feed the structure builder (dfmbrollins/victory-linux-nvidia
  852cc87), never with `VICTORY_BVH_BUILDER=1`; ~130-170 dispatches a frame,
  its frame rate gain not measured yet.

### Where the card waits on the street (2026-12-02): not on memory

On the street route (RTX 4070 on PCIe 3.0 x16, default settings, RT on) the
card is "99 % busy" at ~115 W of 200 and 6 % of its memory bandwidth
(`nvidia-smi dmon`), which looked like a card waiting on PCIe. Measured
(`VICTORY_UM_RESIDENCY_LOG`):

- Title memory the card sees: 3.7 GB in card pools (the write-combined
  memory, which is all of it that goes there: the room for title memory is
  6.1 GB), 11.1 GB in RAM pools (memory the title reaches cached: commits
  of protection 0x22004, ~2.5 GB at 0x100400000-0x1a0400000, and the
  physical pages it maps into its 24 GB view at 0x900400000 and up). The
  card's heap 8.6 of a 10.1 GB budget, steady; nothing moved out.
- The card reads ~2.2 GB/s over PCIe (~150 MB a frame), the same with the
  ray tracing builder off (mem-rtoff: 18.9 frames a second against 15.1:
  ray tracing costs ~13 ms a frame, all of it the card's own work; its
  structures are already on the card).
- Cached title memory put on the card (an opt-in test, not kept: 563 MB of
  the 0x22004 commits, 0.5 GB left under the budget), two runs a side,
  interleaved: 15.7 and 14.0 frames a second against 15.5 and 15.4, PCIe
  reads 2.27-2.38 GB/s on both sides, the picture the same.

So the frame is not held by where title memory lives. What does hold it
looks like what dfmbrollins/victory-linux-nvidia (Kowalski) measured with
Nsight on the same layer: the card's shader throughput mostly unused,
~13,600 small commands and ~1,500 barriers a frame, and 64-lane waves
emulated on 32-lane ones; plus ray tracing's ~13 ms.

### What holds the frame with ray tracing off, and what was tried (2026-12-04/05)

Replays of the frame-rate table (README), RTX 4070, ray tracing off: the
card is 98-99 % busy at 110-132 W of its 200 W, and the processor waits
19-23 ms of a ~47 ms frame for it, so the frame is the card's. No thread of
ours is near a whole core but one of the title's in the prison. Timed at the
title's barriers (`VICTORY_PASS_STAMPS=1`, diagnostics build), the work
between barriers takes 36-41 ms of a 44-53 ms frame in 520-610 passes, none
of them over 5 ms; the title asks ~670 waits a frame for its shader work,
and on NVIDIA each drains the card. Between submissions the card idles ~1 ms
a frame (`VICTORY_CARD_SPANS=1`).

Tried on NVIDIA, none of them a gain:

- the title's barriers waiting only for the stages that worked since the
  last wait, and a write after reads without the caches (from
  cadyx/VIctory-xmem-cadyx): of ~640 waits a frame ~60 left out and ~410 for
  fewer stages, 51.2 ms a frame without, 51.3 with (one replay, A/B phases);
  a barrier drains the card whatever it names, and those left out had
  nothing to drain;
- wide loads (`VICTORY_SHADER_OPT=127`, a warm of its own): the same frame
  rate on both replays (prison 20.5-21.5 against 20.1-21.6, open world
  12-60 s 17.3-18.5 against 16.3-17.6); its pipelines took ~12 runs to
  settle in NVIDIA's cache, the default's take ~2;
- a thread that reads the card's memory all the time (from
  dfmbrollins/victory-linux-nvidia, where it helped): 49.7 ms a frame
  without, 51.3 with, and one processor core busy.

What did give frames is the render scale (README: 0.5 gives 17-24 %).

## Stalls while the title streams

Where the prologue moves from one scene to the next, the frame rate fell to
0.5-2 a second for up to a minute, with the card idle. Every submission waits
for the layer's binds before it (so that the card sees what the title mapped),
and those binds came out up to 5 s after their sending. The title maps
thousands of 64 KiB pages a second there, and nearly every one (209,531 of
211,104 in a run of the route below) where it had released another before:
a bind over a page of title memory in RAM, which NVIDIA's driver has to undo
first.

What NVIDIA's driver takes (RTX 4070, driver 615; a range of 64 KiB pages in
one `vkQueueBindSparse`, the card idle; more under load):

| | first bind | bind over a bound range | unbind |
|---|---|---|---|
| card memory | 0.022 ms | 0.030 ms | 0.014 ms |
| RAM | 0.024 ms | 0.17-0.23 ms | 0.15-0.20 ms |

The cost is a range's, not a page's: 1,024 pages of RAM as one range are
rebound in 1.4 ms, as 1,024 ranges in 179 ms. The title's pages are scattered,
so a flush's pages join into few ranges (4,773 pages in 4,119). It does not
depend on the memory type (cached, coherent or neither), on a second binding
of the memory kept elsewhere, or on the queue family the binds go on (the
transfer family's queue cannot be used at all: windows were bound whole).

So pages of title memory in RAM that the title released at least 500 ms ago
and has not mapped since are taken off the card by the layer on a queue of its
own, after everything submitted until then (`VICTORY_UM_RELEASE_MS`; 0 turns
it off). Nothing waits for those unbinds but a bind of the same page and the
freeing of a pool, and what the title maps there next is a first bind for the
driver. The card no longer sees a page the title released, as on the console;
card memory keeps its binding. In the route's cutscene (two runs each):

| | frames a second (mean) | worst 5 s | 5 s below 8 | longest bind |
|---|---|---|---|---|
| before | 13.7, 14.2 | 1.2, 0.6 | 4, 3 | 3.6 s, 5.1 s |
| released pages unbound ahead | 13.2, 13.2 | 7.7, 9.7 | 3, 0 | 0.35 s, 0.5 s |

RAM rebinds went from 116,000 to 25,000 a run (the rest were released less
than 500 ms before they were mapped again: 40 % under a second).

`tools/route.sh` plays the same few minutes every time (the account picker,
the window scene, the dormitory cutscene to the cell corridor), with
screenshots, and `tools/route_stats.py` sums a run up.

## Settings

They go after the mode (`./run.sh play VICTORY_UM_LOG=2`) or in `run.conf`:
`run.sh` clears `VICTORY_*` from the environment.

| Setting | Effect |
|---|---|
| `VICTORY_GPU=nvidia` | Force the NVIDIA path (picked from the PCI devices otherwise) |
| `VICTORY_UM_CARD_KEEP_MB=6144` | Card memory left to the host's own resources (default: half the card on NVIDIA, 12 GiB on AMD) |
| `VICTORY_UM_RELEASE_MS=500` | How long a page of title memory in RAM must have been released before the layer takes it off the card ahead of time (`0`: never, the card keeps what it was shown until something else is bound there) |
| `VICTORY_UM_BIND_FAMILY=<n>` | The queue family the layer's binds go on (default: the first with sparse binding, NVIDIA's graphics family) |
| `VICTORY_UM_LOG=2` | The layer says more (`0` quiet, `1` two lines every 10 s: binds, submissions that waited for them, the longest flush, split and unaligned pages, card memory handles; the driver's budget and use of each heap and what was allocated through the layer, by kind; since the line before, the longest a bind took from its sending until a submission saw it done, how many took 100 ms or more, and the most sendings not yet done) |
| `VICTORY_UM_LAYER_DISABLE=1` | Load without the layer. xmem has no path without unified memory (no copies kept in step): it stops at the start then |
| `VICTORY_PREPARE=0` | Start without preparing the known pipelines |
| `__GL_SHADER_DISK_CACHE_PATH=<dir>` | NVIDIA's shader cache on disk (default `local/nvidia-shaders` for release play runs, `local/nvidia-shaders-<mode>` for `warm` and `shaders`, none for other builds; set in the environment, it is used for all). A new one makes the slow compute pipelines all in its first run |
| `VICTORY_DISPATCH_WAIT_MS=8000` | What a frame's dispatches wait for their pipelines in all (default: 100 on NVIDIA, 8000 on AMD) |
| `VICTORY_DRAW_WAIT_MS=500` | The same for draws (default: 50 on NVIDIA, 500 on AMD) |
| `VICTORY_WARM_LONGEST_S=300` | `warm`: how long one pipeline may take before it counts as one the compiler hangs on (default 45; `run.sh` gives 180 on NVIDIA, whose compiler takes 41-79 s for the ray-traced sun shadow pipelines: with 45 every warm listed them as bad and they were never made) |
| `VICTORY_LEAVE_OUT=<hash>,...` | Programs left out of every frame, by their shaders' 16-digit hashes (default: none; the two decal-heap defragmenters `02384a60fda6f2d0,22338086ea4c5364` were left out on NVIDIA until they ran as two console lanes a thread). Listing the three ray-traced reflection programs `381ef16494cc782d,8e5d070d8d4793ea,6d7fe7745ab9c6d8` kept the driver's own card memory at 1.2 GB instead of 2.2 GB in most open-world runs (one more grey-face fix while #35 is open), but not always: other heavy ray-tracing programs can still take the extra gigabyte |
| `VICTORY_ALLOCATOR_TRIM=<s>` | Seconds after which a host command allocator, or an idle host list, is made anew (default 60). A reset allocator keeps its memory, which the driver holds on the card outside the memory budget's count (nvidia-smi minus the desktop minus heapUsage). Measured on 2026-12-06, open world 170 s, `VICTORY_EARLY_PIPELINES=used`, two runs each on one build: that gap peaked at 1507 and 1485 MB (66 s) with 60, 982 and 998 MB with 15; nvidia-smi at that time 10168/10162 against 9825/9865 MB, at the end 10045/10124 against 9882/9837. Median frame rate 15.6 against 15.3 and 15.6 (the first 60 s run is void: a build ran beside it), frames of 80 ms or more 115/120 against 124/90. A gap of ~900-1000 MB stays. Default unchanged. |
| `VICTORY_LAZY_HOST_LISTS=1` | Lists of ours hold a host list (and its allocator) only from their first recording call to their submission, instead of from their making on (a new one at each submission). The lists the written-down title lists are translated into wait among spares that never shrink, each with a host list. Measured on 2026-12-06, open world 170 s, `used`, two runs each on one build: host lists alive ~2050 against ~2880, but the gap above only 1365/1335 against 1546/1472 MB at 66 s and 1208/1258 against 1355/1332 at the end; median frame rate 19.8/16.2 against 18.2/16.9, frames of 80 ms or more 88/125 against 95/72 (noise). With `VICTORY_ALLOCATOR_TRIM=15` as well: 925 MB at 66 s, 889 at the end, as the trim alone. Off by default. |
| `VICTORY_PAIR_MEET=0` | Programs whose two host waves can only meet inside branches keep waves of 64, which NVIDIA refuses (default: they meet in pairs) |
| `VICTORY_NOTED_PLACEHOLDERS=1` | The copy of title memory takes the uncommitted blocks of the placeholder reservations the runtime made for the title as placeholders, as noted when they were made, instead of asking the kernel (whose answer, `NtQueryVirtualMemory` class 7, is not there under wine): their holes are not asked about again at every copy (off by default; open-world A/B on 2026-12-06: 16.6 frames a second against 16.5 and 16.2 without, the neutral texture as often, so no gain measured) |
| `VICTORY_EARLY_PIPELINES=used\|route\|n` | Which title pipelines are made at the title's creation of them. Unset: those any earlier run used, and every compute pipeline. `used`: those any earlier run used alone, compute ones too; `route`: those the last run used (`last-route-x.txt`); a number n: the first n of the order file (the last run's first uses first). The rest are made at their first use. Every run writes the file `last-route-x.txt` (`-s.txt` for the smaller console) beside the library, the setting on or off. Each pipeline made takes the driver's code heap on the card, which grows by doubling and is never given back: past ~1 GB of code it takes another 1024 MB (the late +1 GB of the driver's own memory). Measured on 2026-12-06 (one run each, 1440p): open world 170 s, off: 5207 pipelines, the driver's own 2234 MB at the end (+1024 at 134 s), nvidia-smi 11057 MB; `used`: 3781 pipelines, own 1207 MB, smi 10568, no dispatch went without; `route`: 2503 and 2515 pipelines, own 1209 and 1211 MB, but in the second run 6 dispatches went without their pipeline (the last run had drifted). Prologue 115 s, off: own 1745 MB (+513 at 60 s), 9302 of 9318 MB of the budget used; `used`: own 1239 MB, 8894 of 9479. Median frame rate the same (open 16.5 against 15.8, prologue 19.7 against 19.5). Repeated once each: open world off own 2231 MB (+1024 at 46 s), `used` 1208 MB; prologue off 1743 MB, `used` 1237 MB. The 5th percentile of the frame rate varies more between runs than between settings (open off 13.2 and 13.5, `used` 11.7 and 14.5; prologue off 17.3 and 4.8, `used` 12.6 and 15.1); pipelines made in the world (9-14 open, 12-13 prologue) and frames of 80 ms or more (open off 134 and 110, `used` 119 and 107; prologue 71 and 74 against 70 and 77) the same. Off by default. |
| `VICTORY_PIPELINE_WORKERS=10` | Threads making pipelines (default: two thirds of the processors) |
| `VICTORY_BVH_BUILDER=1` | Ray tracing on: the title's structures built and its rays traced (off by default since 2026-12-04; a light estimate stands in) |
| `VICTORY_HOST_RT=report` | A first step towards ray-tracing structures built by the host: the title's calls into the console's structure builder counted, every 10 s in the log (calls by kind, the geometries and their formats, the builder's sizes against the host device's for the same inputs, the title memory the structures lie in, the programs that test rays against structure nodes); every call still goes to the builder (off by default; it costs some CPU) |
| `VICTORY_HOST_RT=1` | As `report`, and the bottom levels the title builds whole or rehydrates, and its top levels (from its instances, each naming the host's bottom level; `VICTORY_HOST_RT_TOPS=0`: not), are built by the host device as well, into buffers of its own (at most 1.5 GB of structures and 512 MB of scratch); nothing reads them but the programs `VICTORY_HOST_RT_SITES=1` changes. Packed 16-bit indices and quantised positions are decoded on the CPU and uploaded (at most 256 MB of the PC's memory); left out, and counted: updates of bottom levels. Off by default. Not with `VICTORY_BVH_BUILDER=1` (then it only counts). Measured on 2026-12-06, prologue 115 s, one build, RT off by default: off (hrt0) 18.8 fps median, 69 frames of 80 ms or more, nvidia-smi at most 11793 MB; on, 4580 bottom levels and 9195 top levels built, 501 MB of structures: 19.5 fps and 76 in one run (hrt2), but in the repeat (hrt2r) from 67 s on 4-6 fps (5.5 median, 176 frames of 80 ms or more); with `VICTORY_HOST_RT_TOPS=0` the same from 72 s (15.8, 165). Every run on had the card at 11935-11953 MB of 12282 and its budget full or nearly: the slow stretch is likely the driver paging (not proven). No device removed, no kernel messages, the picture as off. |
| `VICTORY_HOST_RT_SITES=1` | With `VICTORY_HOST_RT=1`: the structure walks listed in a table (`emit/sites.rs`; now program f607780aa8e502d0's two) are translated as host ray queries against the host's top level of the structure view they name, in place of the title's walk over its own nodes. Only the listed programs are translated anew. Measured on 2026-12-06, prologue 115 s, two runs: the walks ran (2390 dispatches of the program by frame 6125, no device removed); the picture at 25-35 s, before the replay drifts, differs from the same moments without the setting no more than two runs without it differ (mean grey difference 6.1-8.9 against 5.0-7.4); the same slow stretch as above from 67-69 s in both runs (11.9 and 5.5 fps median), as without the setting in hrt2r. Off by default. |
| `VICTORY_HOST_RT_CAPTURE=<dir>` | With `VICTORY_HOST_RT=report` or `1`: the first 300 bottom levels the host would build (at most 256 MB), with their buffers' bytes as the title has them, written to `<dir>` for building out of the game (the ignored test `probe_builds_captured_bottom_levels`, `VICTORY_HOST_RT_PROBE=<dir>`) |
| `VICTORY_AMBIENT_B=<share>[,<most>[,<air>]]` | With `VICTORY_AB=<s>,VICTORY_AMBIENT_B`: the light estimate's other side in an A/B in one run |
| `VICTORY_SKIP_RT_SKINNING=1` | With ray tracing off: the skinning that only feeds the structure builder left out (off; not yet measured) |
| `VICTORY_TEXTURE_POOL_MB=1536` | The most the texture pool holds (default 1536 on NVIDIA, no limit elsewhere; `0`: no limit) |
| `VICTORY_UM_SAMPLER_PLACES=<file>` | The embedded samplers listed there get the same places in NVIDIA's sampler range every run (set by `run.sh` on NVIDIA to `local/sampler-places.txt`; empty: not) |
| `VICTORY_NV_GOLDEN=1` | Put `local/nvidia-shaders-golden` back over NVIDIA's play cache before each release play run (off by default) |
| `VICTORY_POOL_SMALL=0` | Every texture at a multiple of 64 KiB in the pool. Default on NVIDIA (`=1` elsewhere): textures whose top level is 64 KiB at most lie at multiples of 4 KiB, where that takes less (about 1 GB less in the replays; see "Small textures at 4 KiB") |
| `VICTORY_POOL_SMALL_APART=0` | With small textures at 4 KiB: small textures share blocks with the others (default: blocks of their own) |
| `VICTORY_POOL_FULLEST=1` | A texture is cut from the fullest block of its kind with room, not the first one (off: measured no gain; see "The fullest block first") |
| `VICTORY_POOL_SHRINK=1` | The pool's most blocks come down while the card is past 99 % of its budget, and blocks past them go back (off: not shown to help; see "Fewer blocks while the card is past its budget") |
| `VICTORY_TEST_HOLD_MB=<MB>` | A test: so many MB of the card's memory held from `VICTORY_TEST_HOLD_S` (60) seconds after the world is there, given back after `VICTORY_TEST_HOLD_FOR_S` seconds (without it: held to the end; 512 MB held to the end once left the driver timing out at the exit) |
| `VICTORY_HELD_NEUTRAL=0` | A texture slot held back for want of room on the card shows what it showed (default: the neutral texture, so decals are not drawn black meanwhile) |
| `VICTORY_NO_NEUTRAL=1` | A slot that shows the neutral texture shows a tiny copy of its own texture instead (its level of at most 16 texels a side, detiled on the CPU, copied to the card), from a frame later until the texture itself is shown (off by default; after Darner's `noneutral.rs`; see "Tiny copies instead of grey") |
| `VICTORY_NN_TRACE=<n>` | With `VICTORY_NO_NEUTRAL=1`: the log tells every change of what up to `n` slots show (neutral, tiny copy, the texture itself) |
| `VICTORY_INPUT_RECORD=<file>`, `VICTORY_INPUT_REPLAY=<file>` | A playthrough's input written to a file, or played back from one, timed from the world's first frames (a Windows path: `Z:\home\...`). The input repeats exactly, the world does not: two replays of a 158 s keyboard-only walk took the same keys at the same times and still parted after 30-40 s (key edges land on ~70 ms frames, the camera follows on its own, traffic differs). Short straight routes repeat, and the prison's guided walk (~85-125 s in the world); NPC models are picked per run, so compare the player's face and skin greyness, over several shots. While one plays only Escape of the real keys counts, and ends it |
| `VICTORY_TEXTURE_ROOM_CAP_PERCENT=92`, `VICTORY_TEXTURE_ROOM_PERCENT=86` | The two lines past which no new texture is made: the card's use against its budget (92), and its use less the free space of texture blocks plus the room kept for render targets (86) |
| `VICTORY_TARGETS_SETTLED_MB=1024` | Once render targets hold this much and stopped growing for 20 s, the room kept for them (3 GB less what they hold) goes back to textures; it is kept again when they grow by 64 MiB over the most they held (default 1024; it was 1536, which the open world's ~1.5 GB never reached) |
| `VICTORY_POOL_MOVE=1`, `VICTORY_POOL_MOVE_MB=128` | Textures in use are moved out of texture blocks being emptied, up to that many MB a second (off by default; fewer grey slots here, at the cost of re-uploads) |
| `VICTORY_CARD_GUARD=report` or `1` | A guard of the card's memory, off by default (after larp's card budget). Its target is the card's budget less a sixteenth, at least 256 MB (`VICTORY_CARD_GUARD_RESERVE=8`: an eighth; 2 to 64); every 10 s it logs the use against that and what is on the card by class (free space of the texture blocks, title memory pools on the card, textures the title fills, the rest). `1` also makes no texture memory past the target (no new texture block; a texture outside the blocks waits and is asked for again) and lets idle textures go sooner near it. At 2560x1440 (RTX 4070 12 GB, replays) `1` kept the card under its target in the open world, also where the driver's own use grew by 1 GB in one step, at the same frame rate; in the prison such a step of 512 MB still took the card past it (by 0.24 GB, against 0.3-0.43 GB without the guard), with the same stall. Not shown to help yet; at 3840x2160 not measured. With `report` or `1` and `VICTORY_POOL_MOVE`/`VICTORY_POOL_SHRINK`, the log also says what stays in the blocks being emptied, and why |
| `VICTORY_STREAM_BUDGET_MB=<MB>` | The title's streaming budget lowered to that many MB after its pager's init, its category budgets in the same ratio (only lowers; off by default; after larp's `--stream-budget`). Prologue, 2026-12-05: the title's pool use peaks at ~4.9 GB while the scene loads and then stays at ~2.7 GB; 4096 or 3072 only cut that peak (2560x1440: 19.3 against 19.5 fps, the same card memory; 3840x2160: the same 13.7-14.1 fps), 2048 is below the steady use (hitches double, textures pop in). Not a means for smaller cards |
| `VICTORY_TEXTURE_DETAIL=1` or `2` | Streamed textures asked for one or two levels coarser, the nearest too (off by default; after larp's texture detail option). Prologue at 3840x2160, 2026-12-05: the title's streamed pool 0.2 GB smaller, but that room stays free inside the texture blocks and the card still fills to the driver's budget; the same frame rate (13.6 against 14.1 fps) |
| `VICTORY_TITLE_MEMORY=process` | The title is told, when it asks how much memory it uses, the process's whole commit, past its limit too (the answer before 2026-12-06). By default that figure is held to 85 % of its limit: the commit is mostly the layer's (host copies, translated shaders, the driver), and a title told it had nothing left stopped itself (after Darner's 55722bd). The open-world replay of 2026-12-06 did not ask at all in 170 s |
| `VICTORY_STAMPS_TOP=<n>` | With `VICTORY_RT_STAMPS=1` (diagnostics build): how many of the costliest pipelines the stamps' line lists (default 20) |
| `VICTORY_KEEP_GPU_WRITTEN=0` | Uploads from title memory overwrite what a GPU copy wrote into a texture since (default: kept; the "confetti" on faces and shirts) |
| `VICTORY_VRAM_BUDGET_MB=9216` | A ceiling on the card's budget everything sized from it works to |
| `VICTORY_UM_RESIDENCY_LOG=<ms>` | Every `<ms>`: how much title memory the card sees in card pools and in RAM pools, the live pools of each kind, the driver's use and budget of each heap, and the RAM-bound pages by 256 MiB of the title's space (after dfmbrollins/victory-linux-nvidia 8aa2e6c). Street route, RT on: 3.7 GB in card pools, 11.1 GB in RAM pools, card heap 8.6 of 10.1 GB; the card reads ~2.2 GB/s over PCIe with RT on or off |
| `VICTORY_UM_PIPEDUMP=<dir>` | The layer writes each pipeline request (its parts hashed) and each device to `<dir>`, to compare two runs |
| `VICTORY_UM_PIPECHECK=1`, `2`, `3` | The layer makes a compute pipeline that took over a second again: from its cache's data (`1`); from the data an earlier run kept in the dump folder, kept with the cache (`2`) or alone (`3`) |

## Trying another translation of a few programs

Every change to the translator's sources translates every program again: a
translation on disk is taken only if it was made by the same sources
(`VICTORY_SHADER_SOURCE_HASH`, `crates/victory-shader/build.rs`), so the next
start repairs ~25,700 translations (~20 minutes) and the next warm makes all
~94,000 pipelines again (68 minutes on an RTX 4070). To try something on a
few programs without that, the translator has switches that name programs
(`crates/victory-shader/src/emit/switches.rs`), all off unless set:

| Switch | What it does to the programs it names |
|---|---|
| `VICTORY_RETRANSLATE=<programs>:<tag>` | A translation key of their own for each tag: change the tag with any switch below and only these programs are translated again (the rest come from the cache) |
| `VICTORY_HALVES_SYNC=<programs>` | Where a console wave runs as two host waves that exchange through LDS: every meeting a group barrier with every memory fence, and one more barrier before the exchange's write |
| `VICTORY_WAVE_FORM=<programs>:<form>` | A console wave64 compute program on 32-lane waves takes this form first if it translates there: `early-outs`, `skips`, `local`, `local-any`, `pair` |
| `VICTORY_F16_ROUND=<programs>:zero`, `:nearest` or `:clamp` | 16-bit float results rounded toward zero or to nearest whatever the host's `f32tof16` does (driver 615 rounded toward zero, 620.73 to nearest: `wave64_tests`), or (`clamp`) the host's with a finite overflow kept at ±65504 instead of infinity |
| `VICTORY_D16_TYPED=<programs>:float` | Their 16-bit channels of typed buffer views not moved as integers (raw bits through a view of unknown format, undefined for a float format) but as floats through the view's format (77 programs move them so) |
| `VICTORY_LDS_WHOLE=face` or `=<hashes>` | The face network's programs (or those named) given 32 KiB less 512 bytes of shared memory instead of their header's size, the translator's own dwords after it: their accesses past the header's size stay in their own part (the mandy project PR #3262 gives them 32 KiB). A translation key of their own; no effect seen on 620.73's lips |

`<programs>` is a comma list of the 16 hex digits run logs name shaders by,
or `@<file>` with such hashes (a Windows path: `Z:\home\...`); several
entries are separated by `;`. With every switch unset the translations are
byte for byte what they were (checked over all 26,503 containers).

Example: the face network rounded toward zero, nothing else touched:

```sh
VICTORY_RETRANSLATE='@Z:\home\me\face.txt:f16zero' VICTORY_F16_ROUND='@Z:\home\me\face.txt:zero' ./run.sh play
```

## Testing the layer alone

```sh
./setup.sh layer
cc -I deps/vkd3d/khronos/Vulkan-Headers/include nvidia/um-layer/test_layer.c -lvulkan -o /tmp/test_layer
VK_LAYER_PATH=deps/um-layer VK_INSTANCE_LAYERS=VK_LAYER_VICTORY_unified_memory /tmp/test_layer
```
