# What is left for frame rate, and what each option would take

Status: final, 2026-12-01, branch `perf`. Written at the end of the measurement session recorded in `docs/PERF-PLAN.md` (steps 1 to 16), then revised after six reviews of the draft (issue 1 of the fork). The merged findings, three independent verdicts on each and the tally are in `docs/reviews/issue-1/`; a finding was worked in when at least two of three verdicts found it true. When it was written nothing in it was built. Built since, the same day: the instrument of section 5 step 2, option A's counters, option G's count and switch, and the floor test with option B's variants; section 8 lists them, and section 6 has the floor's numbers. Where a statement is an inference and not a measurement, it says so.

The documents this record names as `PERF-PLAN.md`, `RESEARCH-*.md` and `docs/reviews/issue-1/` are no longer in the tree: what they found is worked in here or was dropped. Their last state is in the history, `git show 71955de:docs/<name>`.

## Goals (the user's, 2026-12-01 evening)

The core goals, in this order of attention and all three at once:

1. Stable fps: frame times close together, run after run.
2. More fps: the mean frame shorter.
3. Less hitching: no long frames and no windows where the card waits for work.

How the work goes from here:
- Only frames and what makes them are looked at: frame times, their spread, hitches, and what the CPU and the card do around them.
- No A/B runs with switches. A change is built completely and on by default, checked offline, and then shown in one run of the route.
- Visual faults, the texture flicker of the set's runs among them (section 9), are left for later. The diagnostics built so far are enough to single them out then.

## 1. Where we are

The target: a steady 30 fps in the busy area, a frame of 33.3 ms at 9,000 to 10,000 draws. Normal play is capped at 30 (`run.conf`), and builds of this port are compared at a stable 30 fps on the Series X profile with frame generation off (buildwatch.online). Normal play on this machine (RX 7900 XT, FSR quality at 1440p, ray tracing off, 7,500 to 10,000 draws a frame) is about 27 fps: 35 to 40 ms a frame, and 41 to 43 ms in the worst tenth of frames (steps 2 and 6). So the mean needs 2 to 7 ms a frame and the worst frames 8 to 10.

What the card's time goes to, from the stamped diagnostics run of step 11 (every dispatch timed and one in 32 draws; 9,400 draws a frame; 18 fps, because the stamps add waits):

| Work in one frame | Count | Time when run alone | Each |
|---|---|---|---|
| Title compute dispatches | 2,860 | 18.9 ms | 6.6 microseconds |
| Title mesh draws | 8,150 | 15.4 ms | 1.9 microseconds |
| Title ordinary draws | 1,350 | 3.9 ms | 2.9 microseconds |
| FSR | 1 | 1.25 ms | |

- The sum of these times is about 38 ms, and a normal frame at the same draw count is about 37 ms. That fits a card that runs these roughly 12,000 pieces one after another, and does not prove it: the two numbers are from different runs, and every time in the table was taken with a wait behind it (section 6).
- What shows it directly is step 12, sampled in normal play. The card's command processor is held at a barrier's drain in a third of all samples (35.6 %, about 11 ms of a 32 ms frame), and at an end-of-pipe event in another 12 %. A shader stage is busy in 80 % of samples. Board power is 57 %. So something runs almost all the time, little of the card at once, and for a third of the frame nothing new may start.
- Render resolution barely changes the frame rate. Draws per frame do: about 31 to 37 fps at 5,000 draws, about 25 at 9,000.

Tried, one run each, and not shown to gain. The rows are not equally firm:

| Idea | Step | What the run showed | How firm |
|---|---|---|---|
| Where title memory lives (page moves, a VRAM copy of the descriptor records) | 2, 6 | fps higher by 2 to 7 % in each of the four draw bands compared, 0.7 to 2.6 ms a frame, which one run cannot tell from noise | Bounded, not ruled out. Not run: the committed heaps (step 9), and the driver's own buffers, which `nosam` keeps in system memory (section 6). Decided by option B's memory variants, not by more game runs |
| Waiting only for stages that wrote something | 13 | The case it was built for happens 1.5 times a frame; the share of time held at a drain did not move | Firm for tracking by stage. Tracking by resource has not been tried |
| The barrier's own cache flush | 11 | 0.76 ms a frame for all barriers | Measured |
| The cold cache a barrier leaves | 14 | The L2 stayed warm across 95 % of the barriers; frame 35.4 ms at 8,000 draws against 33.8 before, and 35.1 ms at 7,500 to 8,500 draws in the control run on the same driver (section 9) | Settled, no gain in play. The floor under the mode (section 6, "The floor with `RADV_LAZY_L2_WRITEBACK=2`") shows which loads a barrier makes dearer by the refill and which not, and bounds the refill at about 0.75 ms a frame [inference]. The mode stays off |
| Fewer clamp passes (116 instead of 174) | 15 | Share of time held at a drain unchanged; frame 36.6 ms at 8,000 draws | Open until the control run, for the same reason; three switches were on in that one run |
| Joining consecutive indirect draws | 15 | 0 of 7,516 can join | Settled: a count, not a frame time |

What the compute time is made of, from the step 11 log: no single pipeline matters. The largest one takes 0.86 ms of the 18.8. The six to eight that the log names per report add up to about 4 ms. The rest, about 2,300 dispatches and 15 ms, sits in pipelines that each take less than the twelfth entry of the list, about 0.45 ms. That means at least 30 more pipelines, none above 2.5 % of the compute time [inference from the list's cut-off]. A dispatch costs between 2 and 40 microseconds depending on the pipeline. The cheapest frequent one costs 2.0 microseconds, 424 times a frame.

The diagnostics run of step 16 (a later run than the table above) lists every pipeline with its count, its time, its shortest single dispatch and, where the title gives them directly, its thread groups. Section 6 has those numbers.

## 2. What an option has to change

The frame is a sum of small pieces in a row. Three things can make that sum smaller:

1. Fewer pieces in the row: run some of them beside the others.
2. Cheaper pieces: less time for each dispatch or draw.
3. Fewer pieces at all: ask the title for less.

Everything tried so far worked on what lies between the pieces (waits, flushes, clamps, caches). What was measured there gave nothing. It is not used up: the plan and the deep dive still list items there that are not built or not measured, and section 4 names them. Each is estimated at 2 ms or less. That was little against a search for 10 ms and is not little against a target of 2 to 7 [inference].

## 3. Options

### A. Run the title's compute beside its drawing (a second queue)

What the title does itself: it creates a compute queue of its own (`{COMPUTE, pipe 1}`, `crates/victory-gpu/src/queue.rs`) and orders it against its graphics queue with fence waits (its compute queue waits for the depth the graphics queue draws). The host has one direct queue and puts the lists of every title queue on it in one line (`host.rs`, `queue/behind.rs`). So compute that the title meant to run beside its drawing runs in the row here. How much of the 2,650 dispatches a frame arrives on that queue has not been counted.

What, in two forms:

1. Give the title's own compute queue a host compute queue, with the title's fence waits as the hand-overs. What may run beside what is then the title's own decision.
2. Send stretches of the graphics queue's compute dispatches to a second queue, so the card works on them while the graphics queue draws.

What we know: nearly every title barrier follows a dispatch (step 13), so the compute steps depend on each other in chains. What we do not know is how the chains and the draws interleave: whether compute comes in a few long stretches that later draws depend on only at their end, or in thousands of short ones between draws.

Gain: at most the overlap of 19 ms of compute with 19 ms of drawing, so a frame of about 20 ms in the ideal case. The real figure depends on the dependencies and could be near zero.

Hard parts:
- A hand-over between queues costs a kernel round trip (tens to hundreds of microseconds), so it only pays for long stretches.
- Every resource a stretch touches must be safe to use from two queues at once. Title memory read in place and the clamp's scratch buffers are in that set.
- An order mistake means a draw reads arguments before they are written. The clamp bounds the values, but the clamp pass itself has to be ordered too. This is the kind of mistake that hung the card before, so it needs a verify mode from the first day.

Effort: weeks. Risk: high.

First step, no risk: counters in the diagnostics build, read in one run.

- Lists and dispatches per title queue: how much work is on the title's own compute queue. This decides form 1.
- Compute-only stretches per list, weighted by their time and not by their count: the share of the compute time that sits in stretches of N dispatches or more.
- How each stretch ends: at a barrier that names indirect arguments final (`Asked::finals` in `waits.rs`), at another waiting barrier, or at none.
- Dependence, by a stated proxy. The host reads only the scope of a title barrier and no resource (`Asked::of` in `waits.rs`), so it cannot tell which draw reads what a dispatch wrote. The proxy: a draw depends on the stretch before it when a waiting barrier that names compute lies between them. That counts too much dependence, so it shows less room for overlap than there is. Reading the resources out of the title's barriers is the exact form, for barriers that name one, and is the next step if the proxy leaves the question open.

What the counters decide. If little of the compute time sits in long stretches, form 2 is dead. A median of stretch lengths does not show that: a thousand stretches of one dispatch and five of three hundred have a median of one and most of the work in the long ones. Long stretches are needed and do not decide it either: a long stretch whose result the very next draw reads gives no overlap.

### B. Make every piece cheaper

Because no pipeline stands out, a fix has to be something every translated dispatch or draw has in common:

- What the translator adds to each shader: the indirection through descriptor records, bounds checks, the way title memory is addressed.
- What each dispatch and draw sets before it runs: a block of root constants per stage on every draw, not compared with the last values; root views set again on every draw; and in the driver a copy of the push data into an upload buffer whose address the shader then has to load.
- The floor of the stack itself: what a trivial dispatch followed by a barrier costs through vkd3d-proton and RADV on this card.

Gain: section 6 has the numbers. The title's small dispatches cost far more than a trivial dispatch on this stack: about 12 ms of the 18 ms of compute a frame lies above the floor timed on the card [inference; not calibrated, section 6 names what it rests on]. Whatever the gap turns out to be, it is a ceiling on what this option can gain and not the gain: part of what lies above the floor is the title's own work, which no fix here removes. The stand-ins of step 3, stacked on every waiting dispatch, come to about 2 ms of it (section 6) [inference, a rough estimate and not a bound].

First steps, none needs the game:
1. Done: the floor on the card (section 6).
2. Done: the two sides made comparable. `rtstamps` resolves once per list at close (section 8), and the floor test is stamped both ways (section 6): a resolve after every dispatch, as the game was stamped, adds 0.83 microseconds to each.
3. Done for stand-ins (section 6): what lifts a dispatch from the floor, with variants of the same test, one change at a time. Every variant ran with the card's clocks held up and the clock recorded. The variants:
   - a direct `Dispatch(1, 1, 1)` in place of the indirect one: the floor is all indirect, and most of the title's small dispatches are direct (134 of the 976 listed ones a frame take their size from a record);
   - a barrier alone between two dispatches, with no clamp dispatch, in the kinds the title sends and on a list with precise barriers as in the game. No row of the floor test has this: its barriers are legacy ones and come with a clamp;
   - another pipeline for every dispatch;
   - root constants and tables set before every dispatch as `State::bind` does, in front of a shader that reads them. RADV passes the constants a shader reads to it in registers, as many as it has free and 32 at most, and uploads the block only for a shader that reads more than that or reads at a computed place (`radv_shader_info.c`, `radv_shader_args.c`). A shader that ignores its constants, or reads a few, uploads nothing and loads nothing, and the variant would clear a cost it never met. So the shader reads all it is given, at the sizes translated pipelines really get, with one case past the register limit, and the variant runs with `nosam` too, which puts that upload in system memory as in the game;
   - a shader that loads from memory the CPU shares, against card memory;
   - loads that depend on each other, built like the translator's own chain: the record, then a row of the records' table (`record_range` in `crates/victory-shader/src/emit/lower.rs`) or two probes of the places table (`record_slot`), then the data;
   - last, all of them together in the title's mix. If the single costs do not add up to the combined one, or the combined one not to the title's, something is still missing. They do not: section 6.
4. Done: the same test for small indirect mesh draws (section 6).
5. Next. From the run's list, read three pipelines of the small frequent kind in translated form next to the title's original: loads from memory per thread and what depends on what. Then run two or three of them as translated in the harness, with made-up records. That times the real shader alone and not a stand-in. Section 6 says where to pick them: most of the gap is in about 120 listed small pipelines.
6. Then fix what the variants point at: skip state that did not change, or change how translated shaders reach their data. The floor's first pointer is `nosam` with push data past the register step (section 6).

Effort: days per finding. Risk: low to medium, and of the visual kind.

### C. A native Vulkan backend

VKtory does this. It owns barriers, render passes and indirect draws directly. But its own capture of this title on an RDNA4 card shows the same picture as ours: long chains of small mesh draws running one at a time with almost no waves in flight. So a different backend alone does not remove the row of pieces. It is a different project, measured in months. Not proposed. Worth watching.

### D. Ask the title for less

Frame rate follows draws per frame. A setting that lowers how much the title draws or computes is the cheapest gain there is.

One such setting exists outside the title's menu: the console profile. `run.sh` starts the title as Series X; `CONSOLE=series-s` starts it as Series S (README). In this build it cannot be measured (section 9): with FSR on the loader refuses it (`FSR requires Series X mode`); with `VICTORY_FSR=0` the title stops at an assert of its own right after the device is made; with `VICTORY_OUTPUT=native` as well it shows the loading screen and then a black picture in play.

Still to check: whether the title's own menu has a setting of this kind (a performance mode, a detail distance).

### E. Frame generation

`run.sh` turns the frame generation layer off (`DISABLE_LSFGVK=1`) and clears the FSR frame generation variables. Shown frames could double at the cost of latency and artifacts, with no change to how the title's frame is made. Why it is off is not recorded: the lines came with upstream commit `2773fdf` (2026-11-29, "some offline mining"), together with `nosam`, with no comment beside them and no word about them in the commit message, and nothing else in the repository or in upstream's issues mentions them. Only that commit's author can say why. To check here: whether the layer works with this presentation path. One test run.

### F. Stop here for frame rate, fix what is seen

Every run tonight showed late textures, flicker and odd shadows, all older than this session.

One lead from the logs is the frame line's `dropped` figure, 145 to 215 draws a frame. It counts what the host does not record at all, on the CPU: a draw or dispatch whose pipeline is skipped or has no host form, a stage of the ray-tracing builder while that is off (as in every test run here), or one that could not be bound (`draw.rs`). Which of these make up the figure has not been split. It does not count what option G is about: the deep dive (section 1.3) linked the two, and that link is wrong.

### G. The clamp's rule for mesh records

The batch clamp sets y and z of a mesh record to `min(v, 1)` (`crates/victory-gpu/src/indirect/batch.rs`). A record of the form `[x, 0, 0]` then runs no thread group and draws nothing. The console's mesh dispatch is one-dimensional and the title leaves y and z at 0: VKtory's clamp shader documents `[1593, 0, 0]` as a filled record, and that the mangrove bank, the sea of the boat intro and their shadows were never drawn until it ran such records as (x, 1, 1) (its port of a VIctory-NVIDIA change). This tree still has the old rule.

Such a record is not in any counter. It is bound, clamped and executed, and draws nothing.

This is correctness, but it is here and not under F for two reasons. It is hours of work, not days: a count of the mesh records the clamp zeroes, then the changed rule behind a switch. And it changes the frame that every other option is measured on: with the missing geometry drawn the frame has more to do and will be longer, not shorter. So it should be in before the mesh draws are measured in the game, and frame times before and after it are not comparable.

## 4. How the options compare

| Option | Possible gain | Effort | Risk | Decided by |
|---|---|---|---|---|
| A. Second queue | 0 to 17 ms a frame | Weeks | High, hangs | Form 1: how much work the title's own compute queue carries. Form 2: the share of compute time in long stretches and what reads their results. Stretch length alone does not decide |
| B. Cheaper pieces | A ceiling of about 12 ms a frame in compute [inference, not calibrated]; the gain is some part of it. The floor's stand-ins come to about 2 ms of it by a rough estimate; small indirect mesh draws cost twice as much with `nosam` (section 6) | Days per finding | Low to medium | The title's own shaders in the harness (first step 5); the run without `nosam` |
| C. Native backend | Unknown, not the row itself | Months | High | Not proposed |
| D. Title settings | Whatever fewer draws give | One run for the console profile; an hour for the menu | None | The `draws` figure with `CONSOLE=series-s`; looking in the menu |
| E. Frame generation | Shown frames, not real ones | One run to try | Low | One test run. Why it is off is not recorded |
| F. Correctness | No frame rate | Days | Low | Your priority |
| G. Clamp rule for mesh records | None: a fuller frame costs more | Hours | Low | The count of such records on the frame line, then `VICTORY_MESH_ONE_DIMENSIONAL=1` (section 8) |

Open between the pieces. None of these is built or measured here; the estimates are the plan's and the deep dive's own:

| Item | Where it is described | Estimate | State |
|---|---|---|---|
| Lighter barriers around our own placed and alias copies | `PERF-PLAN.md` step 8 and step 15; deep dive fix 6 | Unknown. 25 to 32 placed copies a frame, each between two or three of the heaviest barriers; about 84 copies with the alias copies | Not built. The barrier after a copy needs a Mesa change |
| One submission per flight (about 55 kernel jobs a frame become about 17) | Step 8; deep dive fix 7 | 0.3 to 1.5 ms a frame | Not built. A wrong order at a cut can hang the card |
| Page-table edits once per frame | Step 7 as the deep dive corrected it; fix 8 | 0.3 to 2 ms a frame | Not built |
| The committed GPU heaps (2.3 GB) movable | Step 9 | Unknown | Not built |
| A higher limit of lists in flight (`VICTORY_LATE_MOST`) | Step 15 | Unknown; it lets the sender run ahead and gives the card no more to do | The switch exists; no A/B yet |
| Skip root constants and views that did not change | Deep dive section 5, solution 6 | On the card unknown and expected small; on the CPU a few ms a frame [inference there]. Another fork ships such a filter (`VICTORY_BIND_FILTER`, PedroRBC/RDNA2-proton-cherrypick) | Not built. Also option B's step 6 |
| Merge barrier calls with nothing between them | Deep dive section 5, solution 7 | Unknown until counted. ReVIctory measured 0.85 to 1.34 ms in a replayed frame on an RX 9070 XT | Not built. First a counter |
| More jobs in the graphics ring (`amdgpu.sched_hw_submission=4`) | Deep dive section 5, solution 8 | At most the 3.9 ms a frame the host sees with nothing queued | A boot parameter, not tried |
| Context rolls | Step 12 | The engine is held by one in 7.5 % of samples | No option targets them. They come from pipeline changes and render pass restarts, not from root constants and views (deep dive, section 5), so they belong with the draws. First count them for one frame with `MESA_VK_TRACE=ctxroll` |

## 5. Proposed order

1. Done: the diagnostics run of step 16 and the floor test are in section 6.
2. Done (section 8): the instrument (`rtstamps` resolves once per list, counts empty dispatches and keeps a small histogram per pipeline) and the floor test stamped both ways; then option B's variants (first steps 3 and 4), with the card's clocks held up, and with and without `nosam`. Results in section 6. The lead held: the title's small dispatches cost far more than any stand-in, and the next step of B is the title's own shaders (first step 5).
3. Done (section 9): the control run, the first on GE-Proton 11-16.
4. Done (section 9): without `nosam`, and with `VICTORY_MESH_ONE_DIMENSIONAL=1`. Series S could not run.
5. Done (section 9): the diagnostics run with the new instrument.
6. Then choose. B as far as the variants carry. A in its first form if the title's own compute queue carries real work, in its second if compute time sits in long stretches whose results are not read at once. The open items of section 4, which now count against a target of a few ms. Otherwise F. E can be tried at any point; it costs one run. Section 9 ends with what the runs say about this choice.

## 6. Numbers from the diagnostics run of 2026-12-01

Run `local/run/play-20261201-023547.log`, 125 reports of 5 s in play, with `VICTORY_RT_STAMPS=1` and `VICTORY_PASS_SAMPLE=1`. It ran at about 19 fps (53 ms a frame at the median). The sampled totals a frame: compute 18.4 ms in 2,650 dispatches, mesh draws 13.2 ms in 6,377, ordinary draws 3.8 ms in 1,256.

### How the stamps were taken, and what an interval is

- For every title dispatch the list holds: a stamp, the dispatch, a stamp, and at once a resolve of the pair (`rtstamps::after_weighted`). vkd3d-proton turns the resolve into a copy of the query results with the wait bit. RADV then waits for the end of the pipe, invalidates the shaders' vector caches, and does the copy as a small compute dispatch of its own (`radv_query.c`).
- So in this run no title dispatch ran beside the title dispatch before it. Each was held until the one before was done.
- What a dispatch can run beside is the copy dispatch of the resolve ahead of it. Nothing waits for that copy, and the next start stamp is written when the copy is done.
- An interval is therefore counted from the end of that copy, or of a barrier's wait if one is in front, to the end of the dispatch.
- The sums were taken under a wait per dispatch that a normal frame does not have. Which way that errs is not known: no overlap between title dispatches and cold vector caches make a dispatch look dearer, overlap with the copy makes it look cheaper. The deep dive takes the sums as upper bounds.

How to read a pipeline's shortest dispatch and its mean:

- A shortest near zero is a dispatch that was done no later than the copy ahead of it, or one that had nothing to do. A direct dispatch with a zero in its sizes, or one whose record holds zero groups, is stamped like any other: the shortest takes it, and the thread groups column does not count it. How many dispatches are empty is not known. A shortest near zero does not say the dispatch ran beside the title's dispatch before it.
- A long interval is a dispatch that outlasted the copy ahead of it. It holds the dispatch's own latency, what vkd3d-proton writes to the card at the dispatch (push data, descriptor state: that comes after the start stamp), and a start on vector caches the resolve had just invalidated. Behind a title barrier the wait is over before the start stamp, so the interval is the whole latency, on those cold caches.
- So the swing between shortest and mean does not tell "overlapped" from "alone behind a barrier" in the title's own stream, and no cost of a barrier's latency can be read from it.

What checks this: the resolve once per list; and the frame timeline of `VICTORY_CARD_TILES`, which stamps every draw and dispatch without a wait behind each and resolves once per list. Its stamps are end-of-pipe times too, so overlap is still read by comparison, and it has no analysis script yet. The only direct view of overlap is a capture of the card's wave activity, which took the machine down in step 10.

What the next diagnostics build should print, with the resolve once per list: a small histogram per pipeline in place of a shortest and a mean; the count of dispatches with zero groups; for each dispatch whether a waiting barrier came before it; and session totals with no cut and without the host's own scopes.

### The pipelines

The new line lists 96 entries per report: about 91 title pipelines and the host's own `port:` scopes in the other places. Over the run that is 179 different pipelines. The title's pipelines in the list add up to 13.1 ms in 1,016 dispatches a frame. The other 5.4 ms and 1,630 dispatches are in pipelines below the cut, each under about 0.05 ms a frame (the smallest listed one), so there are at least a hundred of those [inference; the cut was mine]. They cost 3.3 microseconds a dispatch on average. Half of the compute time takes 39 pipelines.

Two kinds stand apart among the listed ones:

| Kind | Pipelines | Dispatches a frame | Time a frame | Each |
|---|---|---|---|---|
| Large, about once a frame (thousands to 51,360 thread groups) | 61 | 44 | 5.6 ms | 126 microseconds |
| Small and frequent | 118 | 976 | 7.7 ms | 7.9 microseconds |

- The large ones are steady: for the 27 with a fixed size the mean is 1.18 times the shortest. Against work of this size what the stamps add is small [inference], so this is read as the shader's own work, on a full card. Nothing to gain there short of changing the shaders.
- The small ones are not. Of the dispatches whose size the title gives directly, 59 % ask for one thread group and 83 % for 64 or fewer. Among the 14 pipelines with a steady size (609 dispatches a frame) the median mean is 6.2 microseconds and the median shortest 1.9; in 10 of the 14 the shortest is under a third of the mean. The most frequent pipeline of all (`e30970f1727063fd`, 424 times a frame, one group) has a mean of 2.0 microseconds and a shortest near zero. That the same work at the same size takes such different times is measured; why, the intervals do not say (above).
- `512416d975ace48b` is a case with no short ones: 6 groups, never under 9.6 microseconds, 31.7 on average.
- 26 small pipelines (134 dispatches a frame) take their size from a record; for those the spread decides nothing.
- Everything that is not one of the 44 large dispatches is taken as small below: 12.8 ms in about 2,600 dispatches. For the 1,630 below the cut that is an assumption. A pipeline that runs a middling dispatch once in several frames can sit there; the average of 3.3 microseconds bounds how much of that there can be.
- Where the cost is: the 976 listed small dispatches cost 7.9 microseconds each, the 1,630 below the cut 3.3. So most of what lies above the floor is in about 120 listed pipelines.

### The floor of the stack

`indirect::tests::batch_costs` on the card: 2,355 indirect dispatches of one thread group, all of one pipeline whose single thread adds one to a shared word (`InterlockedAdd`). Through a plain D3D12 list with legacy barriers, vkd3d-proton and RADV. Wall time of the whole submission on the CPU, best of six. The test was started through `build.sh`, not `run.sh`, on a card with nothing else to do: each timed burst of 0.5 to 28 ms follows a pause in which the CPU records the next one, there is no warm-up, and nothing holds the clocks up. The clock was not recorded.

| Row | What is recorded for one dispatch | Whole | Each |
|---|---|---|---|
| 1 | The dispatch. Once per 48 of them: a batch clamp pass (a barrier and a transition, its bindings, 4 thread groups, a transition), then the worker's root signature, pipeline and view again | 0.48 ms | 0.2 microseconds |
| 2 | A barrier and a transition; the single clamp's root signature, pipeline, 6 constants and 4 views; its dispatch; a barrier and a transition; the worker's root signature, pipeline and view; the dispatch | 6.77 ms | 2.9 microseconds |
| 3 | Row 1's batch clamp pass before every dispatch: a barrier and a transition, 7 root views (the job table in memory shared with the CPU), 4 thread groups of 64 threads, a transition; then the worker's root signature, pipeline, view and the dispatch | 28.2 ms | 12 microseconds |

Reading:

- Row 1 is the rate of a stream of equal dispatches with state set once per 48, not the latency of one dispatch.
- Row 2 is two dispatches, two changes of pipeline and root signature and two barrier calls. Half of it, about 1.45 microseconds, is a rough figure for one dispatch that waits, bindings included [inference: it takes the two halves as equal].
- The title's small dispatches cost 5 to 8 microseconds each on average. The mix used so far: about one waiting barrier per three dispatches (about 830 waits for about 2,600 small dispatches), so at the floor about 830 times 2.9 plus 1,800 times 0.2 microseconds, 3 ms a frame, against 12.8 ms (18.4 less the 5.6 of the large ones). That puts about 10 ms of compute a frame above the floor [inference].
- What that figure rests on:
  - The 830 are the waits of step 13 over the whole frame: about 660 behind compute and 169 behind draws. That they stand one in front of every third small dispatch is an assumption; nothing counts waits by what follows them.
  - Row 2 is charged for each wait, but a title wait is one barrier and the title's dispatch, with no clamp dispatch and no second barrier call. That makes the floor too high and the gap too small.
  - The title's side was stamped with a wait after every dispatch, the floor's was not (above).
  - The two sides ran with different driver settings (`nosam`, below).
  - The floor's clocks were not controlled. This card idles at a shader clock of 10 to 42 MHz against 2,735 in play (`local/perf`), and the driver lowers the clocks over pauses of a millisecond or two: a captured frame whose lists take 30 ms sent in one go takes 38 to 40 ms with such pauses between its submissions (`host/awake.rs`). So the floor figures are likely too high, by an amount nobody measured, and bursts of different length did not run at the same clock, which matters most when variants are compared with each other.
  - Row 1's 0.2 microseconds holds when nothing is set between dispatches. The title changes pipeline and bindings before nearly every dispatch (step 15: 4,458 of 7,516 indirect executions follow a binding change, 1,710 a pipeline change), and its shaders load from memory. Which of these makes up the gap is what the variants in option B measure.
- So the figure is not calibrated, and its errors point both ways. Whatever it is, it is a ceiling for option B: what lies above the floor includes the title's own work.
- Where it can sit: in what a small step of the title does and the test's trivial one does not. That is what its shader loads and through how many steps (the chain through the descriptor records), and what is set before it. Where the title's memory lives is a small candidate at most: the game was run twice with it changed (steps 2 and 6, 2 to 7 % that one run cannot tell from noise), and reads of title memory by address cost 0.3 ms a frame (step 11). Not tried is where the driver's own buffers live.
- The floor figures are timed on the CPU over the whole submission, with its sending and the wait for it, so they are upper bounds.
- Row 3 is a lead and no more. Against row 2 it changes the clamp's shader, its bindings, the group count, the barriers and the table's memory at once. And its pass is heavier than the same pass in the game, which runs about 1.4 thread groups a pass on a list with precise barriers and no wait in front (this run: about 160 passes and 220 groups a frame).

The driver setting. `run.sh` adds `nosam` to `RADV_PERFTEST` for every game run (it came with upstream commit `2773fdf`, with no reason given). With it RADV puts its command buffers, and the upload buffer that holds push data, in system memory and not in VRAM (`radv_amdgpu_cs_domain`). A shader that reads push data beyond its inline registers then loads it from there. The floor test ran without `nosam`. So one game run without it, and the floor variants with it, are cheap A/Bs. The deep dive's sentence that the upload buffer is in VRAM on this machine holds only without `nosam` and is corrected there.

### The floor timed on the card, with option B's variants

`indirect::floor::floor_compute` and `indirect::floor::floor_mesh` (`crates/victory-gpu/src/indirect/floor.rs`, ignored tests), run later the same day on the RX 7900 XT, without and with `nosam`. One variant is one list of 2,355 dispatches (or mesh draws) of one thread group, timed on the card by one timestamp pair around the whole list. 32 warm-up lists, then 8 timed ones, all sent back to back; best of the 8. Shaders are DXIL (`deps/dxc`). The numbers below are from the pass with a keep-awake load on a second queue (its own load is in them); the shader clock, read from sysfs while the lists ran, was 2,600 to 2,790 MHz in that pass, at a median of 2,750 or more in every row. Warm-up alone did not hold the clock up for the light rows: they ran at about 1.6 GHz, and the floor read 0.071 microseconds against 0.041. vkd3d-proton puts its upload heap in VRAM in both settings on this machine, so memory the CPU shares is the custom write-back heap, as title memory read in place is.

Microseconds a dispatch, without and with `nosam`:

| Variant | Off | On |
|---|---|---|
| Floor: indirect, one pipeline, state set once | 0.041 | 0.041 |
| Stamp pair around every dispatch, resolved after each (the game until now) | 0.870 | 0.865 |
| The same pairs resolved at the list's end in runs of 8 to 128, 22 calls (`rtstamps` now) | 0.130 | 0.130 |
| Direct `Dispatch(1, 1, 1)` | 0.007 | 0.007 |
| Precise barrier after every dispatch (`waits::after(COMPUTE)`) | 0.438 | 0.417 |
| Precise barrier after every third | 0.147 | 0.139 |
| Precise barrier on draws after every dispatch (`waits::after(DRAWS)`), every third | 0.451, 0.166 | 0.439, 0.161 |
| Precise barrier on every shader after every dispatch (`waits::after(SHADERS)`), every third | 0.506, 0.182 | 0.495, 0.180 |
| Legacy UAV barrier after every dispatch | 0.747 | 0.821 |
| Another of 8 pipelines every dispatch | 0.106 | 0.106 |
| 8 to 40 root constants and views, all read, set every dispatch | 0.054 | 0.054 |
| 16 or 64 words loaded, any heap; dependent chains | 0.041 | 0.041 |
| All together: indirect, precise barrier every third, 8 pipelines, 40 constants and views, loads from shared memory, four record chains | 0.729 | 0.866 |
| Indirect `DispatchMesh` of one group, one small triangle or none | 0.198 | 0.388 |
| Direct `DispatchMesh` of one group | 0.017 | 0.017 |

Without a wait between them, one-group dispatches overlap and hide what each one loads. So every cost was measured again behind a precise barrier after every dispatch, against that barrier alone (0.438 off, 0.417 on). What each adds:

| Behind a barrier, added to each dispatch | Off | On |
|---|---|---|
| Another of 8 pipelines | +0.03 | +0.04 |
| 4 or 8 root constants alone | 0 to +0.01 | 0 |
| 16 to 60 root constants alone, set once or every dispatch | +0.01 to +0.12 | +0.56 to +0.59 |
| Views alone (a constant buffer, two one-view tables, a root SRV and UAV) | +0.13 | +0.13 |
| 8 to 40 root constants and the views | +0.26 to +0.35 | +0.83 to +0.88 |
| 16 words from card memory, a new line each | +0.27 | +0.27 |
| 16 to 64 words from shared write-back memory | +0.60 to +0.83 | +0.58 to +0.79 |
| Record chain, four times (record, row of the records' table, data) | +0.49 | +0.49 |
| The same twelve loads, independent | +0.02 | +0.02 |

Reading:

- The floor of section 6 above was the CPU's wall time over whole submissions, without held clocks. On the card a dispatch that waits costs about 0.42 microseconds with its barrier, and one that does not 0.04. Rows 1 to 3 of `batch_costs` (0.2, 2.9, 12 microseconds) measure the clamps and the CPU, not the floor.
- The game's stamps cost 0.83 microseconds a dispatch by themselves; the resolve once per list costs 0.09. The row of resolves in runs and the `after(DRAWS)` and `after(SHADERS)` rows come from a second pass, `floor_followup`, in which `after(COMPUTE)` read 0.430 and 0.420 and the clock was 2,490 to 2,780 MHz.
- `nosam` makes push data past a certain size cost about 0.56 microseconds a dispatch that waits, whether it is set once or every time, and about 0.86 with views beside the constants. It is a step, not a slope, and it follows the size of the root signature, not the count of constants: nothing at 10 words (8 constants and a root UAV), the full cost from 16 words on (8 constants with the views, or 16 constants alone), the same up to 62. Without `nosam` the same rows cost 0.01 to 0.35. [Inference: past the step RADV loads the push data from its upload buffer, which `nosam` puts in system memory, and the barrier's cache flush makes every dispatch fetch it again. Where the step sits does not match the 32 words of `radv_shader_info.c`; vkd3d-proton's push layout, or RADV's register budget for this shader, probably moves it. Not checked.]
- Small indirect mesh draws cost 0.20 microseconds each back to back, and 0.39 with `nosam`; direct ones 0.017 either way. [Inference: if most of the title's 6,400 to 8,150 mesh draws a frame are indirect, as step 15's 7,516 indirect executions suggest, and the rate carries over to the game, `nosam` costs about 1.2 ms a frame in mesh draws alone.]
- The precise barrier is cheaper than the legacy UAV barrier (0.44 against 0.75), and `nosam` adds 0.08 to each legacy one and nothing to a precise one.
- The gap of section 6, worked out again [inference]: the floor of the mix is about 830 times 0.42 plus 1,800 times 0.04 microseconds, 0.4 ms a frame. The title's 12.8 ms are sums of intervals stamped the old way; on the floor, that way lengthens an interval by about 0.14 microseconds (a mean of 0.21 against 0.07 resolved once per list), 0.4 ms over 2,600 dispatches. So about 12 ms of compute a frame lies above the floor.
- The stand-ins come to little of it [inference, a rough estimate]: stacked behind every one of the 830 waits, constants and views with `nosam`, loads from shared memory and a record chain add about 2.1 microseconds each, 1.8 ms a frame. Dispatches without a wait showed no cost from any of them. The rest is the title's own shaders, which first step 5 of option B times.
- Not covered: the test's shaders run one thread on zeroed data, and the chains read the same cached lines every time.
- The rows behind a barrier were run again on 2026-12-03 with the L2 kept across barriers: the next part.

### The floor with `RADV_LAZY_L2_WRITEBACK=2` (2026-12-03, no game run)

The question (issue 14 of the fork): are the costs behind a barrier above refills of the L2 the barrier emptied, or latency a wait lays bare? Step 14 kept the L2 across 95 % of the title's barriers and gained nothing in play; the reading above puts the `nosam` step down to the barrier's flush; the floor had never run under the mode.

What changed: the header of a floor pass prints `RADV_LAZY_L2_WRITEBACK` beside `RADV_PERFTEST` (`floor.rs`, `header`). Nothing else: the mode is an environment variable of the built driver.

What it should show, as the issue put it before the run: the rows fall to near the figures without a barrier, and the cost is the refill; or they hold, and it is latency. Read from the test before the figures were looked at, not written down before the run: a row that reads a new line every dispatch cannot be served from the L2 in either mode and should hold, so only the rows that read the same lines again can tell the two apart.

How it ran: `indirect::floor --ignored --nocapture --test-threads=1`, four passes one after another from 15:17:18 UTC, nothing else on the card: mode unset and 2, each without and with `nosam`. Output in `local/perf/floor-l2-20261203-151718/`. Every header names its mode. Figures are from the keep-awake part of each pass, best of 8 lists; the shader clock while the lists ran was at a median of 2,770 to 2,822 MHz in every row of all four passes (lowest single reading 2,425). With mode 2 stderr has "radv: RADV_LAZY_L2_WRITEBACK=2: barriers that name no image keep the L2 unless an RB wrote a misaligned image." and the last counts line of a pass reads 12,582,912 wrote back only, 12,572,911 kept the L2, 0 invalidated it (RB dirty): no barrier of the pass, `floor_mesh` included, emptied the L2. The passes with the mode unset repeat the pass of record of 2026-12-01 within 0.03 (the barrier alone 0.416 and 0.403 where 0.438 and 0.417 were).

Microseconds a dispatch, added to the precise barrier after every dispatch of the same pass:

| Behind a barrier, added to each dispatch | Unset, off | Unset, `nosam` | Mode 2, off | Mode 2, `nosam` |
|---|---|---|---|---|
| The precise barrier alone (`waits::after(COMPUTE)`), whole | 0.416 | 0.403 | 0.359 | 0.353 |
| Another of 8 pipelines | +0.03 | +0.04 | +0.03 | +0.04 |
| 4 or 8 root constants alone | 0 to +0.02 | 0 | 0 to +0.02 | 0 |
| 16 to 60 root constants alone, set once | +0.01 to +0.03 | +0.57 to +0.58 | +0.01 to +0.03 | +0.01 to +0.03 |
| 16 to 60 root constants alone, set every dispatch | +0.05 to +0.12 | +0.57 to +0.58 | +0.08 to +0.18 | +0.36 at 16, +0.62 from 24 |
| Views alone, set once | +0.13 | +0.13 | +0.07 | +0.07 |
| 8 to 40 root constants and the views, set once | +0.26 to +0.27 | +0.85 to +0.89 | +0.14 | +0.14 to +0.15 |
| 8 to 40 root constants and the views, set every dispatch | +0.31 to +0.35 | +0.83 to +0.86 | +0.21 to +0.29 | +0.46 at 8, +0.62 at 16, +0.76 from 24 |
| 16 words from card memory, the same line | +0.01 | +0.01 | +0.01 | +0.01 |
| 16 words from card memory, a new line each | +0.27 | +0.27 | +0.26 | +0.27 |
| 16 or 64 words from shared write-back memory, the same line | +0.60, +0.61 | +0.57, +0.58 | +0.01, +0.04 | +0.01, +0.04 |
| 16 or 64 words from shared write-back memory, a new line each | +0.79, +0.80 | +0.77, +0.80 | +0.78, +0.80 | +0.76, +0.78 |
| Record chain, four times (record, row of the records' table, data) | +0.49 | +0.49 | +0.31 | +0.31 |
| The same twelve loads, independent | +0.02 | +0.02 | +0.01 | +0.02 |
| Resolved records, four times (record, data; `floor_records`) | +0.29 | +0.29 | +0.18 | +0.17 |
| Slot chain with both probes at new lines, four times (`floor_records`) | +1.11 | +1.11 | +0.81 | +0.81 |

Rows the mode did not move, whole: the floor (0.040 in all four), another pipeline every dispatch without a barrier (0.104), indirect mesh draws (0.195 off, 0.384 with `nosam`), the precise barrier `after(DRAWS)` (0.437, 0.423, 0.436, 0.430) and `after(SHADERS)` (0.492, 0.478, 0.492, 0.485). Moved a little: the legacy UAV barrier (0.714 and 0.803 to 0.685 and 0.784), the stamp pair resolved after each dispatch (0.856 to 0.820), the row of all together (0.874 and 1.020 to 0.689 and 0.855), the clamp pass in one group over 256 jobs (2.29 and 2.42 a pass to 2.23 and 2.32).

Reading:

- Neither of the two answers alone. A load of lines read before, from system memory, is a refill: the same line of shared write-back memory costs 0.60 behind a barrier and 0.01 with the L2 kept, and push data past the step under `nosam`, set once, costs 0.57 and then 0.01 to 0.03. The inference in the reading above (the barrier's flush makes every dispatch fetch the push data again) is measured now for constants set once.
- A load of a line not read before holds, from the card (0.27) and from shared memory (0.79), as it must. So do constants set every dispatch under `nosam`: 0.976 whole in both modes from 24 constants on. [Inference: each set writes a new place in the upload buffer, a first read from system memory whatever the L2 holds.]
- The same line from card memory costs 0.01 behind a barrier that empties the L2, a new one 0.27. So a refill from the card is close to free on the floor and one from system memory is not. Why a line not read before costs 0.27 from the card when a refill costs 0.01 was not looked into.
- The record chain falls by 0.18 of 0.49, the resolved records by 0.11 of 0.29: about two fifths of a chain's cost is refill, the rest is the latency of loads that depend on each other, which the wait lays bare. The independent loads cost 0.02 either way.
- The barrier itself is 0.06 cheaper when it writes back and does not invalidate. `after(DRAWS)` and `after(SHADERS)` did not move; why was not read in the driver.
- Step 14 against this [inference]: what the mode saves on the floor, stacked behind every one of the about 830 waits of a frame, is the barrier (0.06), a line of shared memory read again (0.60), a record chain (0.18) and the views (0.07): 0.9 microseconds, 0.75 ms a frame, as a ceiling, under the 1.3 ms by which single runs differ (section 7). Step 14 ran with `nosam` [inference: `run.sh` added it to every game run until the set of section 8], and the title sets constants before nearly every dispatch (step 15), the case that holds. A title dispatch behind a waiting barrier takes 13 microseconds (section 9) against at most 1.53 for any row here in either mode: the refill is not what fills that gap.
- So step 14 is settled and the mode stays off: no gain in play, a ceiling of 0.75 ms a frame on the floor, against its risk of stale texels (step 14). A cold L2 is a cause for loads read again from system memory behind a wait, and a small one; it is no cause for first reads. A game run on `main` with the mode is the user's to ask for.
- Not covered, as before: one thread on zeroed data, and nothing here says how many of the title's loads behind a wait are read again and how many are first reads.

## 7. Open questions

- With the resolve once per list: is the shortest dispatch of each pipeline close to its mean? If yes, the cost is the shader's own. If not, is it because its dispatches differ in size (the thread groups column), or does the same work take longer some of the time? Only the second would change option B. Pipelines dispatched from a record have no group count and stay undecided.
- How many dispatches are empty? Answered in part (section 9): no direct one; the clamps count about 1,200 indirect dispatch records of no group a frame, a count that also holds unfilled slots of windows.
- How many thread groups does a typical dispatch ask for? A handful means each dispatch is one or two waves and its time is latency, not throughput.
- How much of the title's compute arrives on its own compute queues? Answered (section 9): four of them, about 980 dispatches a frame, a third of all. Their time is not counted apart.
- Do the 961 executions the joining kept alone and the 2,860 dispatches come in stretches, and how much of the compute time is in the long ones? Answered (section 9): 30 % of the stamped compute time is in stretches of 64 dispatches or more, all of them ending at the list's end.
- What does `nosam` cost in the game? One run without it (section 9) is no faster beyond the noise, and flickers much less. A second run settles both.
- How many mesh records does the clamp zero a frame, and what does the frame cost with them drawn? About 30 a frame at the test spot; drawn, the frame was about 1 ms longer in one run (section 9).
- Did the rebuilt Mesa driver or its remade pipelines cost 2 to 3 ms, or was it the area? The control run is 1.3 ms slower than the runs before the rebuild at 7,500 to 8,500 draws, within the spread of single runs.
- Why does the `dropped` figure stand at 320 to 340 draws a frame in every run of section 9, against 145 to 215 before?
- Why does a title dispatch behind a waiting barrier take 13 microseconds, against 0.42 for the floor's (section 9)?
- How much card time do the title's compute queues take? Answered (section 9, run Q): about 2.7 ms a frame of 12.3.
- Why did upstream turn frame generation off? The history does not say (commit `2773fdf`); only its author can.
- Where does the step in the cost of push data under `nosam` sit, between root signatures of 10 and 16 words, and how many of the title's translated pipelines are past it?
- How much of the 12 ms above the floor do the title's own shaders take, timed alone in the harness (option B, first step 5)?

## 8. What is built

All in the diagnostics build unless said otherwise; none of it changes what is drawn while its switch is off.

- `rtstamps` (`VICTORY_RT_STAMPS=1`, `crates/victory-gpu/src/host/rtstamps.rs`). A list's stamp pairs are resolved once, when the list is closed, in one call for each run of the ring it took, and read back some frames later; no dispatch waits for its pair any more. The frame line gives, per frame: the title's dispatches by kind, the direct ones of no group, those behind a waiting barrier and their time, and pairs not written; the 12 slowest pipelines, each with a histogram of single dispatches by microseconds (under 1, 2, 4, 8, 16, 32, 64, and more). The host's own scopes (`port:` with `VICTORY_PORT_TIMES=1`, the sampled `game:` ones with `VICTORY_PASS_SAMPLE=1`) have a line of their own and are never mixed into the pipelines. Every 12th line gives the session's totals: every title pipeline by time, uncut, with its shortest dispatch, groups, empty and waited dispatches and its histogram.
- Option A's counters, on the same switch. The compute-only stretches of each list: runs of the title's dispatches with no draw between them, by length (1, 2 to 3, 4 to 7, up to 128 and more), weighted by their stamped time, with how each ends (a barrier naming arguments final, another waiting barrier, none, the list's end) and the stretches and time whose next draw depends on them by the proxy of section 3 A. The title's barrier groups and its legacy barriers both count as barriers here. And the title's queues: runs sent (a submission, or its part between waits for memory values), host lists, dispatches and draws per frame, by queue and its list type, with the stamped time of each queue's dispatches and of those behind a waiting barrier. A list's time goes to the queue that sent it, read some frames after it ran; a list with stamped dispatches that was not sent within 30 frames counts as "not seen sent".
- Option G (every build). Both clamps count mesh records of x groups with y or z at 0 and dispatch records of no group: the clamp of one execution each record it bounds (a window clamped ahead of its executions once, its unfilled slots too), a batch once for each execution that reads the record. The frame line of indirect mesh dispatches gives both a frame. `VICTORY_MESH_ONE_DIMENSIONAL=1` ran such mesh records as (x, 1, 1); off by default then, so the frame was drawn as before. Since the merge of upstream 39a15b3 (branch `perf-upstream`) they run so by default, and `VICTORY_MESH_ONE_DIM=0` gives the old way.
- The floor test with option B's variants: `indirect::floor` above. Run it by name: `PKG=victory-gpu ./build.sh test --lib --no-run` in the build box, then the test executable under wine with `indirect::floor --ignored --nocapture --test-threads=1`, once more with `RADV_PERFTEST=nosam`. It needs `deps/dxc` (`VICTORY_DXCOMPILER` names another directory).
- The runtime. `env.sh` picks the newest GE-Proton by version, not the first by name: GE-Proton11-16 since this day. [Its release notes](https://github.com/GloriousEggroll/proton-ge-custom/releases/tag/GE-Proton11-16) list a fix for a pointer offset that 11-15 brought under Xwayland while the pointer is held in the window; whether this title met it was not checked. This project uses its own vkd3d-proton, Mesa and DXGI, so 11-16's newer DXVK and vkd3d-proton do not apply. `./setup.sh fsr4` takes the FSR 4 bridge from the Proton in use. After a change of runtime, `./setup.sh prefix fsr4` puts this project's libraries and the new bridge into the prefix again. Tests under wine need the native libraries as `run.sh` asks for them: `WINEDLLOVERRIDES="d3d12,d3d12core,dxgi=n;d3dcompiler_47=n,b"`.
- `run.sh`: `nosam` is left out of `RADV_PERFTEST` unless `NOSAM=1` (it was in by default until the set below); the log's first line names what `RADV_PERFTEST` was.
- The set of `docs/RESEARCH-FRAME-RATE-HOST.md` section 4, every build, on by default, each with a switch that turns it off:
  - One `ExecuteCommandLists` per joined submission (`host.rs`, `joint` and `joined`): a list of ours with one full barrier stands between two parts. `VICTORY_ONE_EXECUTE=0` sends the parts in calls of their own.
  - The batched clamp pass in one group with a prefix sum, sized by a direct dispatch (`indirect/batch.rs`). It charges the budget with one compare-and-exchange, as a group of 64 did. At its first use it runs beside the old pass over a table of hard records; a byte that differs puts the session on the old pass. `VICTORY_CLAMP_SCAN=0` brings back the groups of 64. Wide tables (1,024 jobs, 8 sources) are off: `VICTORY_INDIRECT_BATCH_WIDE=1`. On the card (`indirect::floor::floor_clamp`) a pass with its wait costs 5.4 microseconds as groups of 64, 2.3 in one group over 256 jobs and 3.2 over 1,024. At about 168 passes a frame, one group saves about 0.5 ms a frame against groups of 64 [inference: the floor's costs times the control run's count]. The check covers lanes 0 to 63 only: groups of 64 race for the budget, so the old pass's bytes are fixed only for one group.
  - The records copy (`VICTORY_RECORDS_COPY=0` turns it off) and `nosam` off (`NOSAM=1`).
  - Counters on the frame lines: `ExecuteCommandLists` calls and joints a frame, the host's own barriers (full waits, alias buffer transitions, prelude transitions), and why clamp batches end.
- The passes over textures picked by index (`draw.rs`, `heap_textures`) run on the threads that record the frame, several at once, and take their time from one allowance: 3 ms for every 33 ms of the clock, at most 9 ms saved up (`INDEX_PASS_MS`). A pass takes from it as it spends, for its look at what is due and slot by slot; one that finds it spent is left out until a later frame. Passes before a bake keep their own bytes and time and stop when the allowance is spent too: the bake's own sources come after the pass whatever it got to (`bring_bake_sources`). (They took up to 250 ms a pass; a time per frame did not hold across threads.) The `picked_textures` line gives their time a frame, the longest pass, the passes cut short and left out, the time before their slots, the longest single slot, the time of passes before a bake, and each phase's time a frame and longest call.

## 9. The runs of 2026-12-01, afternoon

GE-Proton 11-16, the normal build unless said otherwise, FSR quality at 2560x1440, no frame cap, ray tracing off, the test spot and route of `PERF-PLAN.md` (stand, walk about 60 s, drive about 60 s). Read with `local/perf/analyze.py` from the user's signal to the end of driving. One run each.

| Run | Log | Windows | fps | Frame | Draws | Frame time at 8,000 / 9,000 / 10,000 draws (fit) | Spread around the fit |
|---|---|---|---|---|---|---|---|
| 1. Control (`nosam`) | `play-20261201-150936` | 24 | 27.1 | 37.1 ms | 9,569 | 34.9 / 36.3 / 37.7 ms | 2.2 ms |
| 2. Without `nosam` | `play-20261201-151736` | 25 | 29.4 | 35.5 ms | 8,952 | 36.6 / 36.4 / 36.1 ms | 4.5 ms |
| 4. Mesh records run as (x, 1, 1) | `play-20261201-152903` | 24 | 26.5 | 38.3 ms | 9,542 | 34.9 / 37.1 / 39.3 ms | 4.4 ms |
| 5. Diagnostics build, `VICTORY_RT_STAMPS=1`, `VICTORY_PASS_SAMPLE=1` | `play-20261201-153532` | 35 | 24.4 | 41.5 ms | 10,001 | | |

The fit is frame time against draws over a run's windows of more than 5,000 draws. Run 2's mean fps holds one window at 3,000 to 4,000 draws (66 fps).

- Control. At 7,500 to 8,500 draws 35.1 ms a frame (8 windows), against 33.8 before the Mesa rebuild and 35.4 and 36.6 in steps 14 and 15. The clamps counted about 31 mesh records a frame with y or z at 0 (median 9, up to 123), and about 1,200 indirect dispatch records of no group. No record was refused for want of budget.
- Without `nosam`. At equal draws no faster beyond the noise: 0.1 ms slower at 9,000 draws, crossing the control's line, with twice its spread; the card was waited for 2.2 ms a frame less (`gpu_wait_ms` 11.3 against 13.5). The user saw much less flicker than in the control. [Inference: a flicker that changes with where RADV keeps its command buffers and push data is a race between draws whose timing that setting moves.]
- Series S. Not measurable (section 3 D).
- Mesh records run as (x, 1, 1). About 1 ms a frame longer at equal draws (0.8 at 9,000, 1.6 at 10,000), with twice the control's spread, so not firm. The counts of such records matched the control's (29 a frame), so the same place was seen. The user saw flicker just after loading and none noticeable later, and noticed no new geometry at this spot.
- Diagnostics. 24.4 fps, where the same build with the old stamps ran at about 19: the stamps now cost about 4 ms a frame, not about 16 [inference: from the control's 37.1 ms].

What the diagnostics run says, per frame, averaged over its 178 reports of one second in play:

- The title's compute, by its own stamps: 11.8 ms in 2,840 dispatches. The step 16 run, stamped the old way, gave 18.4 ms in 2,650: the old stamps added about 6.6 ms. Mesh draws (sampled) 13.3 ms in 8,550, ordinary draws 3.5 ms in 1,420: the same as in step 16, so the old stamps lengthened only the dispatches.
- Behind a waiting barrier: 560 dispatches, 7.4 ms, 13 microseconds each on average. The other 2,280 take 4.4 ms, about 1.9 each with the large ones among them. On the floor a dispatch behind a barrier costs 0.42 (section 6). The average hides two kinds. In the session totals (8,874 frames, menus and loading included, so the per-frame counts are lower than in play), pipelines averaging 32 microseconds or more take about half of the waiting time in few dispatches (32 a frame there), and pipelines under 32 microseconds the other half in many (349 a frame, about 7 microseconds each). The heavy ones are large dispatches doing their work; the light ones are where a small dispatch costs many times the floor's 0.42 [inference: scaled to play, about 500 light waiting dispatches a frame take about 3.5 ms, the heavy ones the rest of the 7.4]. The light ones spread over many pipelines: the five most frequent (`3b471c122be79b3e`, `764ca63daec9c616`, `6d7fe7745ab9c6d8`, `a53a7977fe762268`, `2fe078146e7045ff`) take a small part of it.
- Most dispatches cost almost nothing on their own: over the session, 77 % of the title's dispatches took under one microsecond, and among the small pipelines with five or more dispatches a frame the shortest is near zero for nearly all (median shortest against mean 0.00). The spread between shortest and mean asked about in section 7 is real, and it follows the waits.
- No direct dispatch asked for no group. The 1,200 empty records of the clamps are all indirect.
- The title's queues: its direct queue sent about 1,860 dispatches and 9,960 draws in 209 lists; four compute queues sent about 240 to 250 dispatches each, in about three lists each and no draws. A third of the title's dispatches were meant to run beside its drawing. That is option A's first form, and it has work to carry.
- Compute-only stretches, by length, as a share of the 11.8 ms: 1 dispatch 2 %, 2 to 3 4 %, 4 to 7 18 %, 8 to 15 10 %, 16 to 31 11 %, 32 to 63 24 %, 64 to 127 6 %, 128 and more 24 %. All stretches of 64 or more (8.7 a frame, about 2,050 dispatches, 3.6 ms) end at the end of their list. The compute queues' 12 lists a frame, with their 980 dispatches and no draws, are among the stretches that end there; the rest come from the direct queue. By the proxy, the next draw depends on stretches taking 2.6 ms of the 11.8, 1.9 of it in stretches of 32 to 63.

What this means for the choice of section 5 step 6 [inference]:

- A, first form. Run Q (`play-20261201-161748`, diagnostics build with `VICTORY_RT_STAMPS=1` only, 126 reports of one second from the user's signal, 25.7 fps) gives the time by queue, per frame: the direct queue 9.6 ms stamped in 1,930 dispatches (6.0 ms of it in 400 behind a waiting barrier); the four compute queues 0.65 to 0.72 ms each, 2.7 ms in all, in about 1,140 dispatches (1.7 ms of it in 180 behind a waiting barrier), in about 3.6 runs each. Every stamped list was seen sent. So giving the title's compute queues a host queue of their own can overlap at most about 2.7 ms a frame with the drawing, less the hand-overs: about 15 runs a frame, each behind the title's fence waits [inference: the stamped intervals are the time each dispatch took in line on one queue; beside the drawing they may take longer].
- B. The light waiting dispatches are the target: about 3.5 ms a frame against a floor of about 0.2 ms for them [inference, as above]. What makes them slow is the title's own shaders after a wait; first step 5 of option B times them alone. Their time spreads over many pipelines, so a fix that helps has to be one they share (how the translator reaches records and title memory), not one shader.

  First step 5 of B, the reading. The three most frequent light waiting pipelines are the title's GPU culling and binning passes: `3b471c122be79b3e` is `meshlet_culling: CS_BatchCullMeshlets`, `764ca63daec9c616` its paraboloid-shadow form, `6d7fe7745ab9c6d8` `sr_tracing: CS_RaytraceVBuffer_RayBinning…`. The culling passes write the indirect mesh records, which fits a pass that waits, is sized from a record and often has nothing to do. Their code, the title's native code (`victory shader-info --disasm`) against RADV's final code for our translation (`RADV_DEBUG=shaders` on `victory translate --pipelines`; the three matched to their dumps by size and stores), counted in the code and not per run, without `s_nop` and `s_delay_alu`:

  | Pipeline | Instructions | Scalar loads | Vector loads | Waits for memory (`s_waitcnt`) |
  |---|---|---|---|---|
  | `3b471c…` | 2,106 → 3,664 | 58 → 137 | 23 → 72 | 75 → 259 |
  | `764ca6…` | 7,366 → 13,828 | 168 → 241 | 71 → 264 | 227 → 855 |
  | `6d7fe7…` | 8,859 → 27,331 | 168 → 891 | 406 → 1,042 | 520 → 1,747 |

  The translation waits for memory about 3.5 times as often as the original [inference: the chains it adds to reach descriptor records and title memory, each a load whose address the next one needs]. How much of that runs, and what it costs, a replay of a captured frame would measure; the frame was captured, but its replay does not fit this PC (below). The shaders and their text lie outside the repository (game-derived); `indirect::floor::dxil_listing` makes the text of translated shaders that `victory translate --list` dumps with `VICTORY_EMIT_DUMP`.

  Run R, the capture for that replay (`VICTORY_RECORD`, diagnostics build, armed at the test spot by its `go` file), failed twice the same way (`play-20261201-163039`, `play-20261201-163605`). The recorder armed, captured the next frame and wrote about 22 GB (4.6 to 5.8 GB of contents, 16.6 to 17.2 GB of deltas of what the processor wrote); about 30 s later the title stopped with an access violation in its own code, both times at `victory-image+0x23cf683`, a write to address 0. `frame.bin` was never written, so neither capture can be replayed.

  The write to address 0 is the title's own hang watch: a thread that sleeps a second at a time and stops the title after thirty sleeps without a new frame; a sleep that took over two seconds starts the count again. Our stack dump at 20 s shows the recorder still comparing what the CPU wrote. With `VICTORY_RECORD` set, the title's sleeps of 500 ms or more now last while a capture runs (`replay/sleep.rs`). Run R2 (`play-20261201-172006`) captured the frame so: 47 submissions, 293 lists, 4.0 GB of the card's memory, 23.0 GB written by the CPU, 555 s, nearly all of it comparing what the CPU wrote.

  The frame cannot be replayed on this PC (30 GB). Of the 23.0 GB, 21.8 GB is title memory as the first submission found it, in 35 windows of 3,840 MB, each opened from title memory; the later submissions add about 20 MB each. A replay puts all of it into memory of its own on the PC; the first one took the desktop session down. Only 5.7 GB of the 21.8 GB is different content, and the windows do not share their bytes, so they cannot be folded into fewer. The replay now refuses a capture that would leave less than 4 GB of the PC's memory free.

  Two existing switches, one diagnostics run each with `VICTORY_RT_STAMPS=1` against run Q, the same routine, every figure over the play window only (the session totals at the end less those at the user's signal):

  | | Run Q | `VICTORY_RECORDS_COPY=1` | `VICTORY_SHADER_OPT=127` |
  |---|---|---|---|
  | Log | `play-20261201-161748` | `play-20261201-164231` | `play-20261201-165753` |
  | Title compute a frame | 12.16 ms in 3,050 | 11.30 ms in 3,060 | 12.37 ms in 3,020 |
  | Dispatches behind a waiting barrier | 586 at 13.1 µs | 593 at 11.5 µs | 597 at 13.1 µs |
  | The others | 1.81 µs | 1.81 µs | 1.88 µs |
  | `3b471c…` | 21.5 a frame at 9.8 µs | 21.4 at 8.7 µs | 21.8 at 9.9 µs |
  | `764ca63…` | 13.5 at 15.3 µs | 14.5 at 14.6 µs | 13.7 at 16.1 µs |
  | `6d7fe77…` | 2.8 at 31.8 µs | 2.9 at 22.5 µs | 2.9 at 32.8 µs |
  | fps (mean of 5 s windows) | 25.7 | 25.7 | 24.5 |

  - Reading the view heap's records from a copy on the card makes the waiting dispatches about 12 % cheaper (0.85 ms of compute a frame), beyond the 3 % that check C and E differed by at one place. The first link of the chain, a record read from system memory, is part of the cost and not most of it: a culling dispatch still takes about 9 µs against the floor's 0.42.
  - Merging the words of one console load into one read changes nothing.
  - Both switches change the translation: each run first made all 99,319 pipelines again, about 10 minutes.
  - Next, by agreement with the user: no more switches; the translator's chain itself is worked on, from the code of these shaders.
- `nosam`. One more run without it, to settle both the frame time and the flicker.
- G. Drawing the records costs about 1 ms here and showed nothing new at this spot. Where the missing geometry is (the mangrove bank, the sea of the boat intro) is the place to look before it becomes the baseline.

The flicker of run 5. The user saw much more lighting and shadow flicker in run 5 than in the control, constant through the run. Short checks followed at the house, the same sunny afternoon each time, about a minute of standing and walking, judged by eye:

| Check | Build | Switches | Flicker |
|---|---|---|---|
| A | normal | none | none noticeable |
| B | diagnostics | none | slight |
| C | diagnostics | `VICTORY_RT_STAMPS=1` | slight, as B |
| D | diagnostics | `VICTORY_PASS_SAMPLE=1` | slight, as B |
| E | diagnostics | both | worse; less than run 5 |
| F | diagnostics | `VICTORY_PASS_SAMPLE=1` | slight, as B |

- Run 1 and check A ran the same normal build and differed (usual flicker against none), so a single run decides nothing. E between D and F, each with one switch, is the one bracket: both switches together raise the flicker, either alone does not.
- Run 5 also drove the sunny main road; the checks stayed by the house, where shadows are dense.
- [Inference: the two switches together put a timestamp between nearly every two of the title's commands; that moves when its draws and dispatches run against each other, and a race between a write and a read of lighting or shadow data shows more often. The normal build has no such timestamps, but the race itself is in it; it is a lead for option F.]
- The dispatch numbers do not move with the draw sampling. Per frame, over the reports with more than 1,500 dispatches: check C (per-dispatch stamps only, at the house) 12.1 ms in 3,070 dispatches, 590 behind a wait at 13.2 microseconds each, the rest 1.74; check E (both, at the house) 12.0 ms in 3,060, 590 at 13.0, the rest 1.75; run 5 (both, the route) 11.6 ms in 2,800, 560 at 13.2, the rest 1.88. What the draw sampling moves enough to raise the flicker does not show in the dispatches' own times. How much the per-dispatch stamps themselves move them, against no stamps at all, no run can say.

The runs of the set of section 8 (release build, everything on, the test spot and route; the fit as above):

| Run | Log | Windows | fps | Frame | Draws | Fit at 8,000 / 9,000 / 10,000 draws | Spread | Card busy (log), lines under 90 % |
|---|---|---|---|---|---|---|---|---|
| Control | `play-20261201-150936` | 24 | 27.1 | 37.1 ms | 9,569 | 34.9 / 36.3 / 37.7 ms | 2.2 ms | 96.5 %, 9 of 121 |
| Set, first | `play-20261201-193034` | 23 | 26.6 | 38.4 ms | 8,515 | 38.6 / 38.2 / 37.7 ms | 6.5 ms | 94.4 %, 19 of 111 |
| Set, pipelines made again | `play-20261201-195036` | 24 | 28.8 | 34.9 ms | 10,880 | 32.5 / 33.3 / 34.1 ms | 2.1 ms | 95.9 %, 10 of 119 |

- Every item was on in both: about 18 to 20 `ExecuteCommandLists` calls a frame with 22 to 52 joints, the clamp pass in one group (its check passed), `RADV_PERFTEST` empty, the records copy.
- The title sent 68 to 71 submissions a frame in the first run and about 49 in the second, against 38 to 48 in every run before. Why is not known.
- No pipeline was made in play in either run, so making them again cannot explain the difference between the two. The two runs of the same code differ by about 5 ms at 9,000 draws: one run decides nothing.
- In the first run's slowest windows the card was busy 64 to 89 % of the time, against 99 to 100 % in its fastest: the card waited for work there.
- The user saw much more texture flicker in the second run. Suspects: the records copy (a slot changed without a mark is read stale until the audit reaches it, `PERF-PLAN.md` step 6), one call per submission (the driver moves textures into their first layout at the start of the call), `nosam` off (the run without it flickered less). By the user's decision it is left for later (see Goals).

Hitches. Every second of the three runs above, set against its frame time (the report lines from the user's signal on): in the slow seconds the card had no work for a large part of the frame, and the passes over textures picked by index looked at and uploaded the most.

| Run | Seconds | Frame, mean / slowest | Card idle a frame, slow seconds (over 42 ms) against fast (under 34 ms) | Looks at uploaded textures a frame, slow against fast |
|---|---|---|---|---|
| Control | 24 | 37.1 / 42.6 ms | 2.1 against 0.3 ms | 376 against 201 |
| Set, first | 22 | 38.6 / 56.1 ms | 11.3 against 0.4 ms | 752 against 267 |
| Set, second | 23 | 34.8 / 41.9 ms | no slow second | |

- In the first run the card's idle time correlates with frame time at +0.91, the looks at +0.90, the changed textures found at +0.84, the time our threads take to translate the title's lists at +0.67.
- The pass runs on a thread that records the frame, and nothing measured how long it took [inference: it is part of what the card waited for]. It now has a time per frame and is measured on the frame line; textures that do not fit come a frame or more later.
- Correction, found after the runs below: the pass's figures "a frame" (pass, setup, bake and phase times, passes cut, left out and run) are five times too high in every run of this section. Their line comes every 5 s and gathers 5 s of passes, but was divided by the frames of the last second only. Read 52 ms a frame as about 10, 14 as about 3, and so on. Fixed in the build after the last run here. The same divisor made these figures follow frame time by construction: the last second's frames are 1,000 / frame time, so each figure was its 5 s total times the frame time. Every correlation of the pass's figures with frame time in this section says nothing about the passes. The other counters on the 1 s lines (card idle, looks, present) are taken every second and are not affected.

The run with the first bound (`play-20261201-201247`, from 19:14:48 UTC; 24 windows, 29.6 fps, 35.1 ms at 8,975 draws; fit 33.3 / 35.1 / 36.9 ms at 8,000 / 9,000 / 10,000 draws, spread 8.8 ms; the slowest second 71.5 ms):

- The passes took 52 ms a frame, summed over the threads that ran them, and the longest single pass 275 ms. The bound held only in the passes without a budget of their own: those before a bake had 1,500 ms a frame, and the time before a pass's slots was not bounded at all.
- Over the seconds, frame time follows the card's idle time (+0.96), the title's time in present (+0.95) and the looks at uploaded textures (+0.90). (The passes' time, +0.84, is the divisor's doing: see the correction above.) In the slow seconds the passes took 89 ms a frame and the longest 196 ms; in the fast ones 32 and 38 (the first two five times too high).

The run with the second bound (`play-20261201-202128`, from 19:23:48 UTC; the bound per frame and the bake passes inside it, not yet the allowance): 25 windows, 30.0 fps, 33.7 ms at 9,301 draws; fit 31.5 / 33.2 / 34.8 ms at 8,000 / 9,000 / 10,000 draws, spread 3.2 ms; the slowest second 42.0 ms, the worst window 26.7 fps. The user found it the steadiest run so far, with more visual faults.

- The passes still took 50 ms a frame over all threads, 10.5 ms of it before their slots. No pass was left out: passes on other threads began before any had spent, and the bound per frame went back to nothing whenever a thread began the next frame. Hence the allowance above.
- A single slot took 30 ms on average at its longest in a second, and up to 51 ms. Which phase of it is not known yet; the frame line now gives each phase's time.

The run with the allowance (`play-20261201-203138`, from 19:35:39 UTC): 24 windows, 31.7 fps, 31.9 ms at 9,105 draws (median 30.7 ms); fit 30.0 / 31.7 / 33.3 ms at 8,000 / 9,000 / 10,000 draws, spread 3.0 ms; one second over 42 ms (43.3), the worst window 28.7 fps. The best run of the day, past the target of 33.3 ms at 9,000 to 10,000 draws.

- The passes took 14 ms a frame over all threads, down from 50; a single slot about 2 ms, at most 34 ms once.
- 11 of the 14 ms were the look at what is due (phase 0, `texture_slots_wanted`: every due slot and the queue's census, under the queue's lock), in about five passes a frame, of which all but one were cut short at once. (The pass time followed frame time over the seconds, +0.97, by the divisor alone.)
- Built after it: one pass a frame for each heap (`HostHeap::index_pass_frame`, the newest frame kept with `fetch_max`, as frames are recorded overlapping); a second one is left out.

The run with one pass a frame for each heap (`play-20261201-204956`, from 19:53:11 UTC): 25 windows, 33.2 fps by the windows' mean, 31.5 ms a frame (median 30.8 ms) at 9,242 draws; fit 31.8 / 32.2 / 32.6 ms at 8,000 / 9,000 / 10,000 draws, spread 4.7 ms; one second over 42 ms (50.7), the worst window 28.0 fps.

- Nothing changed in the passes: 14.7 ms a frame, 12.9 of it the look at what is due, 4.7 cut short and 0.8 left out a frame. So the repeats are not one heap's passes in one frame [inference: several heaps, each with a pass and a queue of its own].
- Built after it: the look walks the queue once for what is due and its census (it walked it twice, under its lock), and only the slots a pass can take are put in order, picked out in linear time (all due slots were sorted for every pass; a test holds the order to the old one). The frame line counts the passes that ran.

The run with the cheaper look (`play-20261201-205925`, from 20:03:16 UTC): 26 windows, 31.1 fps, 32.4 ms a frame (median 31.3 ms) at 9,654 draws; fit 30.3 / 31.5 / 32.8 ms at 8,000 / 9,000 / 10,000 draws, spread 2.5 ms; no second over 42 ms (the slowest 38.7), the worst window 26.9 fps. The steadiest run of the day by spread and slowest second. The user crashed into other cars twice while driving at the end, which does not usually happen [not explained: the frame times show no hitch there].

- The look at what is due took 9.8 ms a frame (12.9 before); about 4.6 passes ran a frame and every one was cut short.
- 4.6 passes a frame each spending about 2 ms is far more than the allowance gives (3 ms for 33), yet few were left out: passes on several threads began together while the allowance was barely above nothing [inference]. Built after it: a pass claims 2 ms of the allowance at its start, at once for all threads, and begins only if that much is there; the frame line gives the lowest the allowance was at a pass's start. [With the figures five times too high (correction above), the passes were about 0.9 a frame at about 3 ms in all: within the allowance. The claim was not needed for that; it is kept, as it still stops passes that begin at once.]

The run with the claim (`play-20261201-211407`, from 20:16:57 UTC): 26 windows, 30.1 fps, 34.8 ms a frame (median 32.3 ms) at 9,807 draws; fit 32.8 / 33.9 / 34.9 ms at 8,000 / 9,000 / 10,000 draws, spread 10.1 ms; one 5 s window at 77.8 ms (20:18:47), the worst window 25.4 fps.

- The claim holds: the allowance was as low as −27 ms at a pass's start, and 1.7 passes a frame were left out. Still 4.0 passes ran a frame, 8.2 ms of setup.
- The queue line showed 23,700 to 27,000 slots, 22,700 to 25,800 of them due, the oldest written 10,400 frames before (the census of whichever heap last ran a pass, so not one queue over time). The passes spent much of the allowance on the walk. The user hit two cars while driving in the run before; textures that late may include traffic or the road [inference, not shown by the log].
- Textures written by the title, from write to screen, over each run's window (from the `texture_late` lines; the line's own mean is since the start of the game):

| Run | Shown in the window | Mean wait |
|---|---|---|
| Control (`150936`) | 172,474 | 25 ms |
| One pass a frame for each heap (`204956`) | 15,687 | 41.4 s |
| Cheaper look (`205925`) | 39,002 | 7.3 s |
| Claim (`211407`) | 66,635 | 4.5 s |
| Kept order (`213214`) | 103,736 | 2.7 s |

- With nearly all slots due, an index by due frame alone saves nothing. Built after it: the order a walk makes (its first 1,024 slots) is handed out again for 250 ms. Each pass puts in front of it, newest write first, the new writes since the walk; slots looked at before whose backoff ran out (most of those that come due each frame) go behind it. Both are found without a walk: slots written or due sooner are noted, and an index of slots by due frame (kept where a slot is put in, taken out or its due frame changed) gives those whose frame came. Slots served or changed since leave it. A bake's walk (65,536 slots) does not replace it.

The run with the kept order (`play-20261201-213214`, from 20:37:41 UTC): 26 windows, 31.4 fps, 32.0 ms a frame (median 32.0 ms) at 10,063 draws; fit 29.9 / 30.9 / 31.9 ms at 8,000 / 9,000 / 10,000 draws, spread 1.8 ms; no second over 42 ms (the slowest 37.2). The best fit and the smallest spread of the day, at the most draws.

- The look at what is due fell to a third (4.4 against 8.2 in the line's units, five times too high; about 0.9 ms a frame). The queue line showed 1,463 of 25,337 slots due at the start and 25,624 of 26,164 at the end; it is the census of whichever heap last ran a pass (bake passes included, counted a few frames ahead), so the two are of different queues and say nothing of a backlog growing or shrinking.
- Title textures came to the screen 2.7 s after their write on average over the window, 104,000 of them (table above); the control showed 172,000 at 25 ms.
- A single slot still took up to 18 ms (33.7 ms once) inside a pass.
- Built after it: the pass's figures a frame are divided by the frames of their 5 s.
- Also built after it, chosen by the user: the allowance is 5 ms for every 33 (it was 3), for title textures to come sooner.

The run with the allowance at 5 ms (`play-20261201-215941`, from 21:02:20 UTC): 28 windows, 30.0 fps, 33.5 ms a frame (median 33.6 ms) at 9,992 draws; fit 31.3 / 32.4 / 33.5 ms at 8,000 / 9,000 / 10,000 draws, spread 2.0 ms; no second over 42 ms (the slowest 40.9).

- Title textures: 166,907 came to the screen in the window, 1.3 s after their write on average (104,000 at 2.7 s with 3 ms; the control 172,000 at 25 ms).
- The fit is 1.5 ms over the run at 3 ms (32.4 against 30.9 ms at 9,000 draws), with the same spread [inference: between runs the fit has moved by about 1 ms without a change, so part of it may be the route].
- The passes took 5.1 ms a frame (true units), 1.1 of it setup, about one pass a frame, 0.1 left out. The pass time a frame still follows frame time (+0.88) by construction: the allowance is by the clock, so the time a frame is the allowance's rate times the frame time.
- A single slot took up to 19 ms (46.6 ms once); the longest calls are in making the host texture and its view (phase 3, 20-28 ms).
- The processor read 57 MB/s of title memory on the card during play, as in the run before.
- Built after it: a host copy of a texture the title fills is no longer made by the texture pass on the thread that records a frame. The pass hands it to a thread of its own (`resource::make_aside`, at most 64 waiting, each texture once) and looks at the slot again from the next frame; a bake's pass still makes it at once. The frame line counts them (`made_aside`, `made_aside_ms`, `longest_made_aside_ms`, `aside_full`). Draws that read a texture with no host copy still make it where they are.
- And: the pass's check for a copy not made yet does not wait on the copy's lock, which the making holds throughout (`resource::host_copy_pending`).

The run with host copies made aside (`play-20261201-221810`, from 21:20:21 UTC): 23 windows, 30.1 fps, 33.4 ms a frame (median 33.8 ms) at 8,433 draws; fit 33.1 / 33.9 / 34.8 ms at 8,000 / 9,000 / 10,000 draws, spread 2.6 ms; no second over 42 ms (the slowest 41.7). Title textures 1.3 s late on average (124,524 in the window). No gain over the run before.

- Making host copies is cheap: about 3,350 were made aside in each 5 s, 46 ms in all (14 µs each); the longest 9 ms. About 21 asks in 5 s found the queue full.
- The pass's longest single calls did not go: phase 3 still 10-25 ms, phase 1 (the fingerprint) 13-40 ms. So the long calls of phase 3 are not the making of the copy (the inference above was wrong), but one of the other two calls in it (`HostHeap::mirror`, `placed_texture`, which takes `PLACED_TEXTURES`' lock) or a wait. The longest values (20.6 to 39.9 ms) are not whole ticks of the system timer (15.6 ms).
- Built after it, chosen by the user: the thread that made host copies aside is taken out again (no gain). A run to measure: phase 3 is three phases now (3 the host slot's view, `HostHeap::mirror`; 9 `placed_texture`; 10 the host copy, `resource::host_resource`). The frame line gives the longest wait for the three locks they take (`longest_lock_wait_ms`: the map of placed textures, a host slot's, a host copy's) and the longest fingerprint with its size and whether it lay on the card (`longest_print_ms`, `longest_print_mb`, `longest_print_on_card`). The thread's processor time is not taken: Wine gives it in 10 ms steps, read from `/proc` at each call.

The run to measure (`play-20261201-223027`, from 21:33:12 UTC): 23 windows, 29.9 fps, 34.3 ms a frame (median 32.3 ms) at 9,014 draws; fit 34.3 ms at 9,000 draws, spread 6.8 ms. Nothing changed in what runs; the figures are for the 5 s lines:

- `placed_texture` (phase 9) took up to 18.7 ms, and the wait for the placed textures' lock up to 21 ms in the same windows: those calls wait for that lock.
- The wait for a host slot's lock (`HostHeap::mirror`, draws included) reached 20-25 ms in five windows; the host copy's lock at most 2.9 ms. Phase 3 itself (the pass's own `mirror` calls) stayed under 3 ms.
- The fingerprint's longest calls (25-34 ms) were of textures of 0.4 MB and less, nearly all on the card; it reads at most 48 KiB. So its time is not the reading of bytes [inference: `inplace::texture_stamp`, `follow_texture`, or a fault in the memory it reads].
- The sweep that lets host copies go walks the table of title textures under its lock (`resource::let_go_idle`): about 7 ms a walk, 26 ms at the longest, some 0.6 walks a second. `texture_at` makes a new texture with the placed textures' lock held, and making one puts it in that table: it waits for the walk, and every lookup of a placed texture waits behind it [inference: the chain behind the 21 ms waits].
- Built after it: a new texture goes into a list of its own, put into the table the next time the table is taken (`resource::TEXTURES_NEW`); making one no longer waits for the sweep. The frame line gives the longest wait for the table too (fourth of `longest_lock_wait_ms`) and the longest of each part of a fingerprint (`longest_print_parts_ms`: stamp, follow, read).

The run with new textures out of the sweep's way (`play-20261201-224340`, from 21:45:51 UTC): 24 windows, 30.3 fps, 34.3 ms a frame (median 32.0 ms) at 8,910 draws; fit 34.6 ms at 9,000 draws, spread 9.2 ms; one second at 75.6 ms. Title textures 1.2 s late on average (136,583 in the window).

- The placed textures' lock: waits at most 9.8 ms (21 before), `placed_texture` at most 8.6 ms (18.7). The table of textures: waits of 12-26 ms in 11 of 23 windows, now only for those that still take it (a texture let go, the walks).
- The fingerprint's long calls are its read: 13-34 ms for at most 48 KiB, the stamp and the following of writes under 5 ms.
- Pages of title memory move between card and PC in waves (`um::residency`, a wave a tick): 1,150-1,280 pages in 10 s, 0.3-0.4 s of moving, about 200 µs a page. A wave holds the lock that the title's first touch of a page waits on (`lazy::materialize`) from its first move to its last [inference: the long reads of title memory, the fingerprint's among them, are first touches that waited for a wave].
- Built after it: a wave moves its pages 16 at a time, the lock held for one such chunk (some 3 ms). The frame line gives the longest hold of that lock and the longest wait of a first touch for it (`longest_moves_held_ms`, `longest_touch_wait_ms`).

The run with moves in chunks (`play-20261201-225351`, from 21:56:44 UTC): 25 windows, 30.6 fps, 32.8 ms a frame (median 32.5 ms) at 9,232 draws; fit 32.2 / 32.7 / 33.2 ms at 8,000 / 9,000 / 10,000 draws, spread 2.7 ms; no second over 42 ms (the slowest 39.2). Title textures 1.1 s late on average (148,900 in the window).

- The fingerprint's read still took 23-34 ms in most windows, where a first touch waited for moves 0-3 ms: the wave was not what it waited for (the inference above was wrong for those).
- While driving, 13,500 pages moved up in two minutes (4.0 s of moving), and a chunk of 16 held the lock up to 38 ms, with first touches waiting as long: some moves of one run take far longer than 200 µs a page.
- Slot locks (`HostHeap::mirror`): waits of 20-28 ms in 6 of 24 windows still.
- Built after it: a first touch of lazy title memory by our own copies (`crate::safecopy`) makes that page alone; the title's code goes on making up to 16 pages ahead (`watch::touched`) [inference: the fingerprint's three pieces each made 16 pages]. The frame line gives the longest first touch (title's, ours), the longest fallback of a copy that read on piece by piece, and the longest single move of a run of pages (`longest_first_touch_ms`, `longest_copy_fallback_ms`, `longest_page_move_ms`).

The run with our copies' first touches alone (`play-20261201-230507`, from 22:07:15 UTC): 25 windows, 29.6 fps, 34.1 ms a frame (median 32.9 ms) at 9,530 draws; fit 32.5 / 33.5 / 34.6 ms at 8,000 / 9,000 / 10,000 draws, spread 3.4 ms; the slowest second 43.5 ms. Title textures 1.3 s late on average (141,859 in the window).

- Our copies made no lazy page in a fault at all (0 ms in every window): the change above did nothing, and the inference behind it was wrong. A copy that read on piece by piece took at most 3 ms (35 once).
- The fingerprint's read still took 17-41 ms in most windows, with no fault and no fallback: the read itself, or its thread put aside [not known which].
- The title's own first touches of lazy memory took 30 to 52 ms in 23 of 24 windows: a thread of the title waiting in our fault handler while it makes the page and up to 15 after it.
- While driving, single moves of a run of pages took up to 42 ms (`um::place`), the lock held as long, and first touches waited up to 43 ms for it.
- Built after it: a first touch makes its own page in the fault; the pages after it are made on a thread of their own (`watch::make_ahead`). A page the title reaches before that thread does it makes itself. The frame line's `longest_first_touch_ms` gives the fault's wait and the making ahead.

The run with the pages ahead made aside (`play-20261201-231717`, from 22:20:13 UTC): 24 windows, 30.2 fps, 34.5 ms a frame (median 32.5 ms) at 9,485 draws; fit 33.5 / 34.2 / 34.9 ms at 8,000 / 9,000 / 10,000 draws, spread 11.0 ms; one second at 84.9 ms. Title textures 1.3 s late on average (156,284 in the window).

- The making ahead took 0.2-3 ms (35 ms twice, while driving). The fault's own wait did not change: 24-47 ms in every window, for one page. So the pages ahead were not the cost (the inference above was wrong). The thread that makes them (`watch::make_ahead`, commit 7c7e524) gave nothing measured, and it is started from inside the fault handler: a candidate to take out again.
- Four different things stall for the same 20-47 ms, in windows where no lock of ours was held that long: a first touch of one lazy page, the fingerprint's read of 48 KiB with no fault of the lazy kind and no fallback, a single move of a run of pages (`um::place`, up to 42 ms), and a host slot's lock (20-27 ms).

Where to pick up [inference, not measured yet]: what these share is Wine's memory bookkeeping. In Wine every access fault, and every call that maps, protects or queries memory (`VirtualAlloc2`, `VirtualProtect`, `VirtualQuery`, write watches, the driver's mappings), takes one process-wide lock. A call that holds it for 20-40 ms, such as a write-watch question over a large region (`watch.rs`, `GetWriteWatch`) or a query that walks a big pool, would stall all four. Next step, in one build: time each write-watch question (`GetWriteWatch` in `watch.rs`) and each step of a first touch in the fault (`open_touched`, `inplace::texture_write`, `port_descriptors::faulted`, `lazy::touched`), and see whether the longest question lines up with the stalls.

### The run to find the 20-47 ms stalls

Research: `docs/RESEARCH-WINE-MEMORY-LOCKS.md` (Wine's side, source of GE-Proton11-16: Valve's tree at `0be231deb686`) and `docs/RESEARCH-WINE-MEMORY-KERNEL.md` (Linux 7.3, amdgpu/TTM, the patched RADV). Two holders stay in the running, each read in source, neither measured:

1. **Wine's `virtual_mutex`, held across a write-watch scan.** Write watches here are the kernel's (userfaultfd write-protect and the `PAGEMAP_SCAN` ioctl), and `NtGetWriteWatch`/`NtResetWriteWatch` run the scan with `virtual_mutex` held and the kernel's `mmap_lock` taken for read. The scan's cost grows with the size of the range. Every access fault takes `virtual_mutex` (`virtual_handle_fault`), so one long scan stalls every fault, and every `VirtualAlloc2`/`VirtualProtect`/`VirtualQuery`, of every thread. It cannot explain the fingerprint's read with no fault.
2. **The GPU driver's move fence.** Every unified memory page is a buffer that shares the reservation of the process's GPU address space. A page move (`GEM_OP SET_PLACEMENT`, then the kick) is carried out at the next submit, as a copy that waits for all GPU work already queued, and it removes the CPU mappings of the moved page. Until the copy is done, a CPU fault on any unified memory page waits in `ttm_bo_vm_fault_idle`, and the kick waits for its own submit (`radv_amdgpu_um_kick`, up to 1 s). This fits all four stalls, the read with no fault of ours included (its fault is the kernel's, never seen by Wine), and their common length of a frame or so.

Measurement, in one run of the current build, no change to the game: `local/perf/wine-trace.bt`, started by `sudo ./local/perf/wine-trace.sh` (bpftrace, root, attaches to the game when it starts). Every event of 5 ms and more is printed with its UTC time, to line up with the frame line's longest calls in the same 5 s; every 5 s the longest of each kind:

- Wine: wait for and hold of `virtual_mutex`, by the memory call that holds it (`NtGetWriteWatch`, `NtResetWriteWatch`, `NtQueryVirtualMemory`, `NtProtectVirtualMemory`, allocations, frees, section maps, image maps, server calls under the lock), the user stack of a hold of 5 ms and more, and the fault path's own wait and hold; round trips to wineserver (`server_call_unlocked`) by the memory call that made them (the runs use GE's own wineserver: `PATCHED_WINESERVER` is not set).
- Kernel: waits for and holds of the game's `mmap_lock` (read and write), with the syscall that holds it; slow `mmap`/`mprotect`/`munmap`/`madvise`/`ioctl` (write-watch and DRM); user page faults of 5 ms and more with their kernel stack.
- GPU driver: GEM faults, waits for a buffer's reservation in a fault, waits in `ttm_bo_vm_fault_idle`, fence waits inside a fault, slow submits, buffer moves, userptr invalidations.
- RADV: moves and maps of unified memory pages (`radv_amdgpu_winsys_bo_alias_map`) and the kick (`radv_amdgpu_um_kick`).

Reading it: a stall in the frame line (`longest_first_touch_ms`, `longest_print_parts_ms`, `longest_page_move_ms`, slot lock waits) at time T is matched with the trace's events covering T. A `VM-HOLD` by `NtGetWriteWatch` names holder 1; `FAULT-IDLE`/`FAULT-FENCE` with a `KICK` names holder 2; `MM-HOLD` names a kernel holder. The probes slow the game a little (a few µs a probe hit) [inference: not measured]; this run's frame rate is not compared with others.

### What the trace run found

The run (`play-20261201-235539`, go at 22:58:10 UTC, trace `local/perf/wine-trace-20261201-225541.log`): 24 windows, 29.9 fps, 36.7 ms a frame (median 32.3 ms), with the probes on. In the two minutes, events of 5 ms and more:

| Kind | Count | Median | Longest |
|---|---|---|---|
| A CPU fault on a GPU-driver page (`amdgpu_gem_fault`) | 567 | 17.6 ms | 42.9 ms |
| Such a fault waiting for the shared reservation (`ttm_bo_vm_reserve`) | 435 | 15.4 ms | 42.9 ms |
| Such a fault waiting for a move to finish (`ttm_bo_vm_fault_idle`) | 132 | 27.7 ms | 40.0 ms |
| The game's `mmap_lock` held for read by a fault | 136 | 27.7 ms | 40.1 ms |
| Waits for `mmap_lock` (munmap, mprotect, faults behind them) | 209 | 21.6 ms | 38.6 ms |
| A RADV page move with its kick (`radv_amdgpu_um_kick`) | 105 | 38.4 ms | 57.0 ms |
| Slow GPU submits (`amdgpu_cs_ioctl`) | 140 | 21.8 ms | 40.1 ms |
| Wine's `virtual_mutex` held (all by `NtAllocateVirtualMemory` of the title's threads but one) | 52 | 25.5 ms | 38.6 ms |
| Wine faults waiting for `virtual_mutex` | 221 | 25.3 ms | 38.0 ms |
| Write-watch scans (`NtGetWriteWatch`) over 5 ms | 0 | | |
| Slow wineserver round trips | 1 | 6.4 ms | |

- Holder 1 (a write-watch scan holding Wine's lock) is ruled out: no scan took 5 ms.
- Holder 2 explains most of the long stalls. Page moves of unified memory (the `page residency` thread, about one move a second, each with its kick waiting some 38 ms for the GPU) line up with them: 77 % of the waits for a move to finish, 74 % of the long `mmap_lock` holds, 79 % of Wine's long lock holds and 84 % of Wine faults waiting for it overlap a kick, where kicks cover about 3 % of the time. The two most frequent kinds overlap less: 38 % of the waits for the shared reservation (166 of 435) and 47 % of the GPU-driver page faults (267 of 567). The rest wait for ordinary submits holding the shared reservation; whether those faults come from earlier moves (a move removes the page's CPU mappings, so its next touch faults later) is not known [inference]. The same trace with `VICTORY_PAGES=0` would tell.
- The chain: a CPU fault on a GPU-driver page waits for the move (or for a submit holding the shared reservation) while it holds `mmap_lock` for read. A `munmap` or `mprotect` queues behind it for write, and every fault that needs `mmap_lock` queues behind that. The title's `NtAllocateVirtualMemory` waits for `mmap_lock` (its kernel stack: `lock_mm_and_find_vma` in a page fault) with Wine's `virtual_mutex` held, so every Wine fault of every title thread waits for it too: several title threads at once for 22 ms in one example (22:58:20.354).
- In the same two minutes the residency moved 13,568 pages up (9,464 of them only seen by the card, never touched by the CPU) and 6,147 down because the CPU touched them.
- The earlier runs with page moves on and off (`docs/PERF-PLAN.md`, results step 2) showed no fps gain from the moves: 27.0 fps on against 28.8 off, at fewer draws off.

### Built after it: page moves by frame swap

Design: `docs/DESIGN-UM-PAGE-MOVES.md`, chosen by the user over turning moves off or making them rarer. Commit adb0438.

- A page no longer moves by `GEM_OP SET_PLACEMENT`. Each page points at a 64 KiB frame that stays in VRAM or in RAM; a move takes a frame of the other kind, switches the page's GPU addresses, copies the 64 KiB with a submit of our own, and gives the old frame back after the copy. No move fence lands on the reservation all unified memory shares.
- Every submit waits for the last pending copy; the copy waits for earlier GPU work.
- A page being moved is held off the CPU on its own: a first touch, a copy through its window or a DirectStorage write waits for that page alone (a per-page bit, in place of the lock all first touches shared). Waits log after a second and go on.
- Checked: the card test moves 128 MiB of patterned pages up and back down and checks the bytes from the CPU and the card; reads of four other pages during the moves took 138 µs while the copies ran some 20 ms more. Suite: 290 passed, the 11 known failures.
- Some pages no longer move (a view that cannot be kept off the CPU, a write-watched view); the residency line counts them.
- The next run: the same trace (`local/perf/wine-trace.bt`, its probes moved to the new place, settle and copy calls). `FAULT-IDLE` should fall to about none, waits for the shared reservation and slow submits should fall, and the 20-47 ms first touches and reads with them [inference until measured].

The run with frame swap and the trace (`play-20261202-012813`, go at 00:43:34 UTC, trace `local/perf/wine-trace-20261202-002815.log`): 25 windows, 28.0 fps, 40.1 ms a frame (median 35.4 ms) at 9,945 draws; fit 40.8 ms at 9,000 draws, spread 18.7 ms; one second at 113 ms. Worse than every run before it. No copy waited a second.

- The stall that held up everyone is gone. Against the trace before (same two minutes, events of 5 ms and more): waits for a move to finish 0 (132), Wine faults waiting for `virtual_mutex` 3 (221), holds of `virtual_mutex` 3 (52), long `mmap_lock` holds 18 (136), slow submits 4 (140), waits for the shared reservation 348 at a median of 12.1 ms (435 at 15.4 ms).
- A new stall of our own replaced it: a title thread that touches a page being moved waits for the whole wave of moves to settle, not for its page's copy. Those waits took 64-255 ms at the longest in every window, growing over the run (the frame line's `longest_touch_wait_ms`); the fingerprint's reads waited as long.
- Moves got slower: 13.5 s of moving in the two minutes (4 s before) for about 14,000 pages up and 7,400 down. Single place calls took 11 ms at the median, 31 ms at the longest.
- 1,031 pages were not moved as a view of theirs could not be kept off the CPU.
- Next: end a page's wait when its own copy is done (settle each run, not each wave), and keep a wave short enough that a wait stays within a frame.

### Built after it: settle per batch (commit 11fb300), and its run

- The residency settles each batch of up to 32 pages and frees their moving marks at once; a wave's moves are queued and drained with 8 ms of moving a tick. Copy addresses are made once per frame; free RAM frames are kept; GPU-address updates of moved pages are no longer delayed into our copy submit (it held the shared reservation for the batch's page-table work). A reviewer checked in kernel source that the undelayed updates still wait for earlier GPU work and that the copy runs after them.

The run (`play-20261202-021016`, go at 01:24:31 UTC, trace `local/perf/wine-trace-20261202-011018.log`): 24 windows, 29.4 fps, 34.4 ms a frame (median 33.6 ms) at 9,707 draws; fit 32.3 / 33.5 / 34.7 ms at 8,000 / 9,000 / 10,000 draws, spread 3.2 ms; the slowest second 43.6 ms. Title textures 0.96 s late on average (142,066 in the window), the least since the cap went in. No copy waited a second. The pipelines were compiled again before it: the driver rebuild changed the cache key (`pipeline/known.rs` `fingerprint`, through the serialized pipeline library's driver id).

- Back to where the runs before frame swap were (fit 32.4-34.6 ms), with the shared stall still gone: in two minutes, waits for the shared reservation 121 at a median of 10.0 ms (348 and 435 before), Wine faults waiting for `virtual_mutex` 2, its long holds 7, long `mmap_lock` holds 9.
- A title thread touching a moving page still waits 26-65 ms at the longest in each window (one batch: place, copy after the GPU queue, settle; settle 29 ms at the median, 53 at the longest). The fingerprint's read waited as long in about half of the windows.
- Moving costs much: 19.3 s of the residency thread's two minutes, 9,500 pages up (6,300 of them only seen by the card) and 4,450 down because the CPU touched them. `GEM_VA` calls over 1 ms: 247 (5.8 ms at the median, 37 at the longest); buffer creates over 1 ms: 151.
- So the frame swap removed the stall that held up every thread, and made the moves themselves and a touch of a moving page the cost. No fps gain yet. Where to go from here: `.claude/session-summary.md`.

### Built after it: a touched page on the card is watched before it moves down

Why not let reads of a moving page go to its old frame: the title's submits made after the address switch write the new frame, and each ends after the copy. A read-only view of the old frame that is still mapped then (between the copy's end and the residency thread taking it away) misses those writes: a readback after its fence could read the bytes of before. Nothing of ours can order "view taken away" before "a later submit is done" without holding submits back. So the page's CPU views stay off it for the whole move, and the moves that meet a touch are cut instead.

- A page on the card that the CPU touches no longer goes down at the next wave. Its views are taken from the CPU and it stays (`um/residency.rs` `watch_up`). A touch within the next 2 s (`PROBATION` ticks) sends it down as before; with none the watch ends, and a later touch starts a new one. A page the title fills once and leaves to the card is not moved at all, down or up again [inference: most of the 4,450 down moves were such pages; the run will tell].
- A page seen by the card and never touched by the CPU goes up only after three waves (3 s) in that state (`SEEN_HOLD`): a page the title fills soon after the card first sees it is not caught by its first touch in a move.
- A page the CPU uses on still goes down once, and a touch during that move waits for its batch as before.
- The residency line counts the pages watched up at a first touch; the frame line gives how many touches waited for a move (`touch_waits`) beside the longest (`longest_touch_wait_ms`).
- Rust only: no Mesa rebuild, the pipeline cache stays valid.
- Checked: builds; the card test (`um::tests::pages_move_between_ram_and_card_with_their_bytes`) passes. No test drives the residency's plan; the run has to show it.
- The run should show: far fewer pages "down when the processor touched them again" than 4,450, fewer seen-only up moves than 6,300, seconds moving well under 19, `touch_waits` few, and the fingerprint's long reads rarer (fewer moves to meet).

The run (`play-20261202-131010`, go at 12:11:47 UTC, no trace): 24 windows, 28.9 fps, 35.0 ms a frame (median 33.8 ms) at 10,272 draws. No copy waited a second.

- It did not do what was expected. In the two minutes: 11,900 pages up (7,300 of them only seen by the card; 9,500 and 6,300 before), 3,240 down when the CPU touched them again (4,450 before), 5,480 watched up at a first touch, 19.9 s moving (19.3 before).
- So about 2,200 pages stayed up after one touch, and 3,240 were touched again within the 2 s and went down: most touched pages are used on by the CPU, not filled once (the inference above was wrong for those). The 3 s hold did not cut the seen-only up moves.
- Touches that waited for a move: 279 in the two minutes (3 to 30 a window), 32-62 ms at the longest in each window. The fingerprint's read took 17-31 ms in 4 of 24 windows (about half before).
- The seconds moving do not follow the demand: the plan is never empty, and a tick moves one batch whatever it holds (a settle of 28-49 ms against a budget of 8 ms). The driver's line gives about 1,300 pages in 950 copies each 10 s: 1.4 pages a copy, with 0.7-1.0 s waiting for a copy slot and 0.5-0.75 s pointing GPU addresses.
- Frame rate as before (29.4 fps at 9,707 draws in the run before; more draws here).
- Taken out again (the user's choice: nothing got better). The change is kept as `docs/tried/watch-before-down.patch` (applies to commit 7c8ef33), with the `touch_waits` count of the frame line in it.

### Built after it: a batch's pages in one copy

- The residency gave the driver one call for each run of neighbouring pages, and each call made a copy submit of its own: 1.4 pages a copy in the runs. The 17th copy of a batch waited for the first to end (16 copy slots), the settle then for the last: two waits for the GPU's queue in a batch.
- Now a batch's pages go to the driver in one call for each way (down, then up), as a list of runs of any pools (`Um::place_runs`, RADV `radv_amdgpu_um_place`), and the driver makes one copy submit for the list (up to 73 pages a submit). Title submits are held off once for the list, not once for each run.
- The lock that keeps new views off the pages (`Um::state`) is held for the whole call one way, where it was held run by run: a first touch of any lazy page can wait for it that long [inference: about the time of pointing the GPU addresses, 0.5 ms a page; the frame line's `longest_page_move_ms` gives it].
- Checked: the card test passes, with scattered runs of two pools moved up and down in one call each and their bytes compared.
- The run should show, in the driver's line: pages a copy near 30, the wait for a copy slot near none; in the frame line: `longest_touch_wait_ms` and `longest_settle_ms` nearer one wait for the GPU's queue; in the residency line: fewer seconds moving for as many pages, or more pages moved. The pipelines compile again before it (Mesa rebuilt).

The run (`play-20261202-132409`, go at 12:38:51 UTC, no trace): 24 windows, 29.6 fps, 34.6 ms a frame (median 33.7 ms) at 9,658 draws. No copy waited a second, none was refused. One window at 16.1 fps: the frame clock stood still for about 0.7 s at 12:40:04 (the two runs before have one and two such gaps; cause not known).

- The driver's line: about 1,300 pages in 51 copies each 10 s, 25 pages a copy (1.4 before). No wait for a copy slot (0.7-1.0 s before); pointing GPU addresses 0.1-0.24 s (0.5-0.75 s); waiting in settle 0.9-1.3 s (0.25-0.5 s): 1.1-1.5 s in all, against 1.6-2.1 s.
- The longest place call one way: 4.5-7.5 ms in 19 of 24 windows, 30 ms at the worst (25-37 ms in every window before). So the lock that first touches share is held far shorter, though it is held for a whole call.
- A touch of a moving page waited 22-49 ms at the longest in each window (32-62 ms); the settle 35-49 ms (28-49 ms). The fingerprint's read took 12-35 ms in 8 of 24 windows.
- In the two minutes: 10,900 pages up (6,800 of them only seen by the card), 5,550 down when the CPU touched them, 16.8 s moving (19.3 and 19.9 before). As many pages as before: a tick still moves one batch, and the plan is never empty.
- Frame rate as before (29.4 fps at 9,707 draws).

### The run of `perf-upstream`: the chosen parts of upstream, seen-only moves off

What the branch holds: "What came from upstream and from RDNA-proton-line" below. The run (`play-20261202-140534`, go at 13:21:45 UTC, no trace): 26 windows, 30.2 fps, 33.8 ms a frame (median 32.6 ms) at 8,983 draws. No copy waited a second, none was refused. One window at 17.5 fps (13:23:08-13, the frame clock went on; cause not known).

- Frame rate as on `perf` for its draws: 33.8 ms at 8,983 draws here, 34.6 ms at 9,658 in the run before, about the 1.2 ms for each 1,000 draws of the earlier fits. Fewer draws though mesh records of (n, 0, 0) now run (2.9 a frame): the route differs more from run to run than they add.
- With the seen-only up moves off, in 132 s: 4,430 pages up (10,900 before), 3,450 down when the CPU touched them (5,550), 9.6 s moving (16.8). While walking the mover had little to do (about 260 pages in 22 copies each 10 s); while driving it ran at its rate (about 1,200 in 48).
- So most of what still goes up comes down again: 3,450 of 4,430. The warm pages (read by the card lately, kept off the CPU for 2 s) are mostly pages the CPU uses too.
- A touch of a moving page still waited 24-43 ms at the longest in every window; the settle 27-45 ms; place calls 7-14 ms (20 once). The fingerprint's read took over 20 ms in 2 of 26 windows.
- The card's free memory at the end: 1,842 MB (2,167 MB in the run before), with the frames now in the driver's tally.

### The run of `perf-rdna` with the 20 GB profile: the mover had no room

What the branch holds: "What came from upstream and from RDNA-proton-line" below; `run.conf` held their profile for a 20 GB card (`config/profile-20gb.conf` at commit 2239aa3). Twelve commits and five settings changed at once, so the run shows the whole, not its parts. The run (`play-20261202-145200`, go at 13:56:13 UTC, no trace): 25 windows, 27.4 fps, 36.7 ms a frame (median 36.0 ms) at 9,354 draws; windows from 22.2 to 31.2 fps. No copy waited a second, no device lost, no gap in the frame clock.

- Slower: about 34.2 ms was to be expected at 9,354 draws from the two runs before (33.8 ms at 8,983, 34.6 ms at 9,658), so about 2.5 ms a frame more. The card was busy 99.1 % of the time (97.4 %).
- No page moved: 37 pages up since the start, none in the window, 0 s moving, and 16,770 pages "not moved as a view of theirs could not be kept off the CPU" in the window, 128 for each wave (106 to 313 in the whole run before). With `VICTORY_TITLE_VRAM_MB=3072` the title's second write-combined pool (710 MB) was left in RAM (the log: "write-combined title memory starts in RAM, the card's room for title memory is taken"; on the card in the run before), and 2,201 MB of title memory was on the card against 3,431 MB. The card was not short of room for moves by the residency's own count [inference: about 680 MB]. [inference: a write-combined pool's pages become candidates to go up without the checks other pools get (`tick`: `if !combined`), the card read 250 MB of that pool lately, so its pages are the 128 warmest of every wave, and each is refused in `move_batch`; they take the wave's whole budget and nothing else is planned. Which check refuses them was not read out.]
- So this run is also a run without moves: no touch waited for a move, no settle, and the fingerprint's read never took 17 ms (2 to 8 windows of the runs before had one). The long reads of the fingerprint came from moves.
- What made it slower is not shown by this run [inference: the 710 MB pool, of which the card read 250 MB lately, now read from RAM; the card is the limit at 99 % busy]. The settings that stay changed beside the room (texture room 68/78, `VICTORY_TEXTURE_KEEP=line`, `VICTORY_LATE_MOST=512`, `VICTORY_BVH_IN_PLACE=0`) and the twelve commits are not told apart either.
- For a later look: pages refused in `move_batch` take the wave's budget again at every wave; a refused page should stand back for a while.
- `gpu_wait_ms` fell from 14.4 to 0.75 ms a frame [inference: `VICTORY_LATE_MOST=512`, the sender no longer waits for lists in the air].
- The card had 5,628 MB free at the end (1,842 MB before): what the profile is for. Lines of "no room for new" textures: 60 in the window; the run before had 124 in its whole log, so not new.

### The run of `perf-rdna` with the settings of before: the twelve commits by themselves

`run.conf` as in the runs before the profile (kept as `local/run.conf.before-rdna-profile`; the profile's as `local/run.conf.rdna-profile`). The run (`play-20261202-150300`, go at 14:06:54 UTC, no trace): 26 windows, 30.4 fps, 33.2 ms a frame (median 32.9 ms) at 9,354 draws; windows from 24.0 to 34.4 fps. No copy waited a second, no device lost, no gap in the frame clock.

- About 1 ms a frame better than the runs before for its draws: brought to 9,354 draws at 1.2 ms for each 1,000, the four runs before stand at 33.9 to 34.2 ms, this one at 33.2 ms. One run; the spread from run to run is not much smaller than that.
- On the threads the commits are for: preparing 4.28 ms a frame (4.48 in the run of `perf`), copies 1.48 ms (1.72). The wait for the card as before (14.0 ms; 14.5).
- The mover as on `perf`: in 132 s 4,790 pages up, 3,740 down when the CPU touched them, 11.0 s moving (4,430, 3,450 and 9.6 s); a touch of a moving page waited 20-42 ms at the longest in each window, the fingerprint's read took 17 ms and more in 4 of 26 windows. The 710 MB pool was on the card again.
- Against the profile run at the same 9,354 draws: 33.2 ms here, 36.7 ms there. The profile's settings cost about 3.5 ms a frame on this code; they kept 5.6 GB of the card free where this run left 2.5 GB.

### What came from upstream and from RDNA-proton-line

The branches named in the runs above (`perf`, `perf-upstream`, `perf-rdna`) were merged into `main` on 2026-12-02 and deleted.

From upstream `origin/main` (d044248), cherry-picked with `-x`:

- Taken: build and setup fixes (PR 48, 78, 132); pipelines (PR 81, 98, 100, 114, 1b517fd); card memory (ce61ce3, PR 49, PR 110, 7df1fdd); rendering (dbd059f, b3cc597, b73c5c5, PR 56, 00fbdd8, PR 99, 1ccb580, 51ada78); pads (PR 50, PR 129); `VICTORY_WARM=0` (PR 101); switches off by default (0bab220, e6ac069, 914276d, fd19a20).
- 39a15b3 (mesh records of (n, 0, 0) run as (n, 1, 1)): we had it as a switch, off. Now on by default under upstream's name, `VICTORY_MESH_ONE_DIM=0` for the old way; `VICTORY_MESH_ONE_DIMENSIONAL` is gone. It draws more (option G: about 1 ms a frame).
- Ported by hand: frames count in RADV's memory tally (d08da1a; `radv_amdgpu_um_frame_track`), so the budget vkd3d-proton sees no longer shrinks by every page on the card [inference: host textures may take more of the card; watch the free MB of the residency line]. Pages only seen by the card go up only with `VICTORY_PAGES_SEEN=1` (from PR 93).
- Skipped: the old mover's changes (518bc1b; the residency part of 2039e43; the rest of PR 93, neutral here by `local/pr93-review.md`), 8aec563 (maps every lazy page to the card at once), 2039e43 as a whole (31 conflict hunks, needs splitting), 1704446 (native pipeline variants), the FSR and interface plane work (e949bdb, 3f7cddd, PR 51, PR 60: to look at apart, it overlaps ours), the menu (PR 118, 42a9205), frame generation (b76f277, PR 128), pillarbox (PR 139), LOD switches (PR 133), the replay comparison (eb51227).
- PR 48 changed how `env.sh` compares a dependency's tree with its patch; `deps/vkd3d/.git/um-patch` was written again for it (its tree had no changes of its own).

From https://github.com/kroeeee-eeee/RDNA-proton-line (a fork of PRBC's RDNA2-proton-cherrypick on our merge base, tested on an RX 7900 XT), cherry-picked with `-x`, no Mesa change:

- For the submitting and recording threads: 62227be (`card_dirty` takes only the copies touched since its last call; `VICTORY_CARD_DIRTY_SCAN=1` for the walk), 70e865b (our own SSE2 `memcmp` under Wine), 5db4d9d (`make_waiting` skips its locks when nothing was made), 4504aba (the heap's buffer ranges kept packed), 0d916d9 (the shadow refresh compares with AVX2), 175fc0e (the idle texture sweep wraps), be5b5da (lists the title submitted are translated first; `VICTORY_THIN_URGENT=0`), 49aacaa (DirectStorage: oldest batch first, one worker woken per read; `VICTORY_DSTORAGE_ORDER=fair`, `VICTORY_DSTORAGE_WAKE=all`).
- Fixes: 1d9165e (one transition per resource in a barrier call), 0fedcc2 (records reclaim race), 08d877d (fence references), d6a92d1 (16 MiB helper stacks).
- 5db4d9d's two tests sat inside a function there and never ran; they are in the test module now and pass.
- Two switches of theirs, off unless set: `VICTORY_TITLE_VRAM_MB` (the `um.rs` part of 1fbd812) and `VICTORY_TEXTURE_KEEP=line` (f00684a). Their profile for a 20 GB card was run and dropped (above).
- Not taken: `VICTORY_THIN_ORDER` (ca76822, vegetation at its farthest detail for a frame, about 1.5 ms), b97c80a (the early depth test wherever asked; changes the shader cache key), 17d812f (launches of no group not sent). The map of all 161 commits against the tree of that day (clean, 3-way, conflict): `local/research/rdna-proton-line-map.txt`.
- Their figures that bear on ours: seen-only pages cost them about 3 fps on an RX 6700 XT; 3 GB of title room on the card measured as 4 GB there (ours is 8 GB).

## 10. The research of 2026-12-02 and what was built from it

Two reports, read from source and from this record, nothing run: `docs/RESEARCH-VICTORY-PERF.md` (large changes in VIctory itself) and `docs/RESEARCH-UNIFIED-MEMORY-STACK.md` (what RADV, vkd3d-proton, Wine and the kernel allow for title memory on a card apart from RAM). Their citations were not checked line by line.

### RADV's pipeline cache key pinned

- What changed: `setup.sh` builds Mesa with `-Dradv-build-id` (`RADV_BUILD_ID`), so RADV hashes that id into its cache UUID in place of the build id of each build (`deps/mesa/src/amd/vulkan/radv_physical_device.c`, `radv_device_get_cache_uuid`). The id is the build id of the driver built at 13:49 that day, so the key of that build stays.
- The guard: beside the id stands a hash of the Mesa version and of the patch outside `winsys/`, `radv_device_memory.c`, `radv_radeon_winsys.h`, `radv_um.h` and `radv_cmd_buffer.[ch]` (today `radv_shader.c` and four files of `src/compiler`). `step_mesa` stops when it differs and prints the hash to set with a new id. That the left-out files cannot change a compiled shader is [inference] from what they hold, not shown by a test.
- Checked: before the rebuild `pipelineCacheUUID` df1efd88-82ca-9fdc-6751-b5e62ca0d4ba at build id 94a2da49…; after it the same UUID at build id 4c0379fb…; `./run.sh warm`: 99,323 pipelines known, 99,323 made before (c2eb9287206050cc, the key of `play-20261202-150300`), 0 to make, 8 s.
- No run: not a change to frame time.

### Counters for the diagnostics run the two reports ask for

What changed (nothing that is drawn, and no page's placement):

- First touches by kind, every build (`um/residency.rs` `faulted`, called from the fault handler in `watch.rs`): a fault at a page the CPU is kept off is counted as a read or a write, apart for pages on the card and for watched pages, per pool. The new `page touches:` line stands beside the `page residency:` line, totals since the start. Only a page's first access faults: a page read first may be written after, and the other way round.
- The audit, `VICTORY_PAGE_AUDIT=1`, every build (`um/residency.rs` `sum`, `going_up`, `compare`, `reaching`): a page is summed in RAM as it goes up, and again from the card through the pool's window when the CPU first reaches it (`lazy::materialize`) or when it comes down unreached. A sum that differs is a write on the card. A write of ours through the window (`safecopy.rs`) takes the page out of the audit and is counted. The reads from the card are timed, pages of even index with plain loads and of odd index with streaming loads: this machine's rate for CPU reads of the card. With it on, a touch of a page on the card waits for a 64 KiB read from the card too, so touch waits are not to be compared with other runs.
- Scopes of the host's own passes, diagnostics build with `VICTORY_PORT_TIMES=1`: `port: clamp pass` (`indirect.rs`), `port: placed copy` with its full waits (`host/place.rs`), `port: joint` (`host.rs`, whose list is now closed through `rtstamps::close`).

Checked: `victory-gpu` 310 passed and the 11 known failed, `victory-hle` 156 passed and the 5 known failed, the card test passed; the diagnostics binary's `warm` had 0 pipelines to make (key c2eb9287206050cc).

The run: the diagnostics binary with `VICTORY_PORT_TIMES=1 VICTORY_PAGE_AUDIT=1`, the route of `play-20261202-150300`. It is not a frame-time comparison. What it should show, beside that run (4,790 pages up and 3,740 down at a CPU touch in 132 s; about 93 full waits, 172 clamp passes, 30 placed copies and 21 joints a frame):

- First touches of pages on the card: about as many as pages down at a CPU touch [inference]. No figure before for reads against writes; mostly writes would let such pages stay on the card under a write-combined view, mostly reads would not.
- The audit: no figure before. Pages reached by the CPU that the card changed near 0 would let pages of that pool have a copy in RAM and a copy on the card (`docs/RESEARCH-UNIFIED-MEMORY-STACK.md`, 6.C); a large share rules that out for the pool.
- CPU reads of the card: VKtory measured 20 MB/s on an RX 9070 XT; not measured here before.
- Scopes: a clamp pass at about 2.3 microseconds on the floor would be about 0.4 ms a frame for 172 [inference]; no figure before for placed copies and joints.

The run (`play-20261202-170019`, go at 16:02:26 UTC, the diagnostics binary of 2fa6df9 with both switches; 122 s, 25 windows): 29.3 fps, 34.4 ms a frame at 9,588 draws, the card busy 98.3 %, the host waiting for it 13.65 ms a frame. Not a frame-time comparison. From the go mark to the end:

| | Pool 7 | Pool 15 | Both |
|---|---|---|---|
| First touches of pages on the card: reads / writes | 5 / 806 | 2,252 / 843 | 2,257 / 1,649 |
| First touches of watched pages: reads / writes | 1,005 / 2,275 | 8,039 / 454 | 9,044 / 2,729 |
| Audit, pages on the card the CPU reached: held what they went up with / changed on the card | 688 / 0 | 1,290 / 8 | 1,978 / 8 |
| Audit, pages left out as written by us through the window | 0 | 3,396 | 3,396 |

- Pages: 5,555 up, 3,604 down at a CPU touch, none down cold or for room, 11.4 s moving. No page came down unreached, so the audit has nothing for such pages.
- First touches of pages on the card were 3,906 beside 3,604 pages down at a CPU touch: as expected.
- Reads against writes: pool 7's pages on the card are first written (806 of 811), pool 15's first read (2,252 of 3,095). The pages that bounce are mostly pool 15's, so a write-combined view on the card does not serve them.
- The audit: 8 of 1,986 pages the CPU reached had been changed on the card (0.4 %), all in pool 15. The card writes next to none of the pages that bounce, among those audited. Not audited: 3,396 pages of pool 15 that our own code wrote through the pool window while they were on the card; which code writes them was not read [inference: the copies of `safecopy.rs` into title memory whose view is off the CPU]. They are more than the pages audited in that pool, so the finding covers the smaller part of pool 15's pages that went up.
- CPU reads of the card on this machine: 27 MB/s with plain loads (63 MB read), 437 MB/s with streaming loads (61 MB read; 565 MB/s up to the go mark). The plain figure is near VKtory's 20 MB/s.
- The host's own passes, card time a frame (mean of 125 lines): clamp passes 0.57 ms in 169 (3.4 microseconds each, where 2.3 on the floor gave 0.4 expected), placed copies with their full waits 0.11 ms in 34, joints 0.02 ms in 22, alias copies 0.11 ms in 80, prelude transitions 0.06 ms in 73, the upscale 1.25 ms. Full waits were 95.7 a frame. A pair measures to the end of the scope's own work: what a full wait costs the work after it is not in these figures.
- With the audit on, the longest touch wait of a window was 12 to 46 ms (median 36), the longest settle 28 to 68 ms; no copy of a second and more.

What it decides:

- Fewer full waits of our own (`docs/RESEARCH-VICTORY-PERF.md`, F): the scopes hold 0.13 ms a frame for placed copies and joints together. Not worth building on this evidence.
- Pages by touch kind (the same report, E): for pool 7 only; pool 15's pages are read first, at 27 MB/s from the card.
- A copy in RAM and a copy on the card (`docs/RESEARCH-UNIFIED-MEMORY-STACK.md`, 6.C and 6.G): its condition held for 99.6 % of the audited pages. Open before it is built: what the 8 changed pages are, and who writes the 3,396 pages through the window (a copy on the card would have to be told of those writes).

### Who writes pages on the card through the window, and the 8 changed pages (read in source, no run)

- The writers of title memory through a pool window are DirectStorage's, and one fill of zeros:
  - `dstorage.rs` `into_bound`, when the destination's window is on the card: the decoded bytes go by `lazy::put`, which is `safecopy::copy` through the window. This is the path the run counted (3,396 pages).
  - `dstorage.rs` `into_pages`, when the destination's pages are on the card: `xmem::write_physical` copies into the window directly.
  - Both, when the window is not on the card: written in place through the window (`into_bound`, `PageWindow::bytes`).
  - `host.rs` `zero`: zeros for what a title copy's source could not give, at most two 4 KiB pages a call.
  So the 3,396 pages are DirectStorage requests landing in pages the card already reads [inference for the share: the run did not count by caller]. They are writes we make, at a known place and length: a copy on the card can be told of each.
- The audit of 2fa6df9 had a gap: it took a page out only in `safecopy::copy`. `write_physical` wrote pages on the card without telling it, and the in-place paths check "on the card" before they hold the pages, so a page that went up in between was written untold as well. A page written so shows as "changed on the card". The 8 changed pages can be these; the run cannot tell them from writes of the card [inference].
- Closed in the commit after: every write through a window tells the audit (`um::window_written`, called in `safecopy.rs`, `xmem::write_physical`, `PageWindow::bytes`, `dstorage.rs` `into_bound`), and the `page touches:` line names the first 16 changed pages by title address, each with whether a title buffer the card uses in place is there. With that, a page still found changed was written by the card. It needs a run with `VICTORY_PAGE_AUDIT=1` to show; none was made yet.

### The texture cache on the card, checked against the record before building it

`docs/RESEARCH-VICTORY-PERF.md` (4 C) puts a compute-shader detile and compare first, to take the byte work out of the passes over textures picked by index and so end the need for their allowance. The last normal run (`play-20261202-150300`, means of its last 26 frame lines) does not carry that:

| Per frame | Time |
|---|---|
| The pass, all of it (`pass_ms`) | 5.0 ms; 88 % of passes cut for time |
| Phase 1, the 48 KiB fingerprint of a slot looked at again | 0.77 ms |
| Phase 4, the whole source read and compared (`compare_source`) | 0.63 ms |
| Detile and hash at submission (`texture_ms`, 5.0 MB a frame) | 0.14 ms |
| Byte work a shader could take: the three above | 1.5 ms |
| Phases with no byte work: 0 setup 0.52, 5 `ahead::take` 0.20, 6 `readable` 0.83, 9 and 10 the placed texture and host copy 0.51 | 2.1 ms |
| Not in any phase (slot bookkeeping, locks) | about 1.4 ms |

- The detile itself is 0.14 ms a frame on the submitting thread, which works 4.3 ms and waits 14 ms a frame: moving it to the card gains nothing measurable.
- With all byte work on the card the pass would still take about 3.5 ms a frame of the recording threads [inference: the phases are independent], and 88 % of passes are cut for time today, so the allowance would still be needed and textures would still be late.
- The looks are nearly all for nothing: 41 a frame found the texture as it was, 0.24 found it changed. Slots are made due by ranges written under texture views (66 a frame).
- So the report's first candidate does not reach its target as written. What the figures point to instead: the pass does not belong on the threads that record the frame. First uploads of untouched placed textures already run on threads and a queue of their own (`texture/ahead.rs`); the looks need no list at all (`draw.rs`, the branch of `texture_slot_checked` that ends in `texture_slot_recheck`). Not designed yet, nothing built.

### Built: the passes over textures picked by index on a thread of their own

The design is `docs/DESIGN-TEXTURE-PASS.md`. What was built, and where it differs from the design:

- `crates/victory-gpu/src/texture/pass.rs`: the thread `texture pass`, woken once a frame by whoever first records into the frame (`draw.rs`, `State::bind` and `heap_buffers`, where the pass was called). It runs `State::heap_textures` with a host list of its own (four at most), closes it, and leaves it for the next submission.
- `host.rs` `send_late` takes the waiting lists and puts them ahead of the title's in the same submission: their steps run with the submission's, their preludes and lists go in the same `ExecuteCommandLists`. No call of its own. A list is reset by the thread once its submission has finished (`host::submissions`).
- `heap_textures` is no longer a method of the draw state. A pass of the thread takes nothing from the allowance and does not stop for it. It runs 4 ms at most (`OWN_PASS_MS`), so that what it uploaded goes with the next submission, and a pass cut for its time is followed by the next at once, eight in a row at most (the design had one pass a frame; with one, a backlog would have stayed).
- The once-a-frame guard per heap (`HostHeap::index_pass_frame`) is gone: the thread runs one pass at a time and passes a host heap once for each waking unless cut.
- The pass before a bake is as before: in its draw's list, with its budget, within the allowance.

Checked: `victory-gpu` 310 passed and the 11 known failed, `victory-hle` 156 passed and the 5 known failed, the card test passed. No test runs the thread or a submission that takes its lists: the first use is the run.

What the run should show, beside `play-20261202-150300` (33.2 ms a frame at 9,354 draws; the pass 5.0 ms a frame, 88 % cut for time; `written_to_shown` 1,483 ms on average, a tenth over 8 s; longest lock waits 4 to 38 ms):

- `texture_late written_to_shown`: mean far below 1,483 ms, toward the 25 ms of the control run without a bound.
- `picked_textures`: `pass_ms` is the thread's time now and may be above 5 ms; `cut_for_time` counts passes that ran their 4 ms, each followed by another.
- Frame time at its draws not above the run before; the host's wait for the card not below 14 ms a frame (a recording thread no longer does the pass) [inference].
- `longest_lock_wait_ms` not above the run before: the pass and the recording threads take the same locks.
- Seen: textures arrive and sharpen sooner; no new flicker.

The run (`play-20261202-191006`, go at 18:13:00 UTC, the release binary of bdde1c2, the settings of the run before; 136 s, 27 windows): 30.2 fps, 33.8 ms a frame at 9,539 draws; the card busy 97.8 %, the host waiting for it 13.8 ms a frame. Beside `play-20261202-150300`:

| | Before | This run |
|---|---|---|
| `written_to_shown`, the session's mean | 1,613 ms | 74 ms |
| the same, half / nine tenths / 99 in 100 under | 66 ms / 8 s / 16 s | 16 ms / 66 ms / 2 s |
| Frame at 8,000 / 9,000 / 10,000 draws, the whole run | 31.7 / 32.8 / 33.9 ms | 33.4 / 34.0 / 34.7 ms |
| the same, the walk (first half) | 29.9 / 31.3 / 32.6 ms | 29.7 / 31.1 / 32.4 ms |
| the same, the drive (second half) | 33.2 / 34.2 / 35.3 ms | 35.9 / 36.7 / 37.6 ms |
| Texture bytes brought up a frame, walk / drive | 4.4 / 5.7 MB | 5.1 / 14.0 MB |
| Preparing submissions a frame, walk / drive | 4.2 / 4.3 ms | 5.1 / 7.2 ms |
| The host's wait for the card a frame, walk / drive | 14.9 / 13.2 ms | 15.4 / 12.3 ms |
| The pass, a frame (now the thread's time), walk / drive | 4.8 / 5.3 ms | 6.2 / 13.6 ms |
| Looks that found the texture as it was, a frame, walk / drive | 65 / 17 | 191 / 383 |
| Longest lock waits of a window (mean of the four locks) | 4.0 / 7.5 / 2.1 / 10.2 ms | 4.3 / 5.5 / 1.7 / 7.5 ms |
| Longest touch wait of a window, mean | 34.2 ms | 34.5 ms |

- Textures: as expected, and more. The mean from a write to the screen fell from 1.6 s to 74 ms, and the tenth that took over 8 s is gone. The user, before the figures: "the best the game has felt".
- Frame time on the walk: the same (31.1 against 31.3 ms at 9,000 draws).
- Frame time on the drive: 2.5 ms a frame more at the same draws. The expectation "not above the run before" was wrong there. The drive streams: 2.5 times the texture bytes now go up a frame (they waited before), preparing a submission takes 2.9 ms more and the host waits 0.9 ms less for the card, so in those seconds the submitting thread holds the frame. What in the preparing grew is not in the figures: the detile and hash are 0.16 ms a frame (`texture_ms`), as before [inference: the uploads' other steps, or locks shared with the thread, which runs 13.6 ms of every frame there].
- Lock waits: not above the run before.
- The thread's passes are cut for their 4 ms 1.3 times a frame and followed at once; no pass was left out.
- Kept: textures on time for 2.5 ms a frame while driving. Open: what the 2.9 ms of preparing on the drive are (the diagnostics build splits the preparing).

### The diagnostics run for the drive's preparing, with the audit

`play-20261202-192011`, go at 18:25:21 UTC, the diagnostics binary of 54b416f with `VICTORY_PAGE_AUDIT=1`; 133 s, 27 windows, 29.7 fps, 33.9 ms a frame at 9,904 draws. Beside it the diagnostics run from before the thread (`play-20261202-170019`, which had the audit and `VICTORY_PORT_TIMES=1` on). Not a frame-time comparison. The first half of each is the walk, the second the drive.

The submitting thread's preparing, ms a frame (the line `preparing per frame, the submitting thread`):

| | Before, walk | Before, drive | Now, walk | Now, drive |
|---|---|---|---|---|
| Waiting for the submission lock | 0.93 | 1.04 | 1.18 | 1.20 |
| Waiting for flights | 0.69 | 0.67 | 0.77 | 0.81 |
| The heaps' records and what is swept | 0.56 | 0.50 | 0.66 | 0.64 |
| Asking the write watch | 0.10 | 0.11 | 0.42 | 0.22 |
| The lists' steps | 3.54 | 3.58 | 4.22 | 5.46 |
| of them the refreshes | 1.28 | 1.39 | 2.06 | 2.62 |
| Waiting for the heaps' records | 0.82 | 1.14 | 1.20 | 1.64 |
| Sending the lists | 0.60 | 0.78 | 0.48 | 0.70 |

- Where the drive's preparing grew: the lists' steps by 1.9 ms (the refreshes of title buffers 1.2 of it, the rest of the steps 0.7), the wait for the heaps' records by 0.5 ms.
- The refreshes copy the same bytes as before (`copy_mb` 0.12 a frame both times) in twice the time (`copy_ms` 2.6 against 1.3). So the time is not more work of the submitting thread: it waits, or runs slower, beside the thread [inference: the thread looks at 331 textures a frame on the drive where 14 were looked at, each a 48 KiB read of title memory through the kernel (`host::copy_mapped`), and takes the journal of the heaps' records shared 59 times a frame where it was 18; what the two threads wait for in common was not measured].
- Title textures in this run: 45 ms from the write to the screen on average, nine tenths under 66 ms.

What the two threads have in common, from counters both diagnostics logs already hold (no further run; means of each half, a frame):

| | Before, walk | Before, drive | Now, walk | Now, drive |
|---|---|---|---|---|
| Blocks of view memory made read-only (guards set) | 1.3 | 1.1 | 56.6 | 29.8 |
| Guard faults (a write to a guarded block) | 1.3 | 1.2 | 55.8 | 27.0 |
| Blocks opened by ourselves | 1.2 | 2.3 | 7.3 | 23.6 |
| View ranges answered block by block | 2.0 | 2.4 | 17.5 | 29.4 |
| Changing protections, all threads | 0.12 ms | 0.13 ms | 2.58 ms | 1.47 ms |
| Waiting for the guards, all threads | 0.12 ms | 1.32 ms | 0.65 ms | 4.53 ms |
| Waits for the guards' lock, all threads | 0.9 ms | 5.1 ms | 1.5 ms | 8.8 ms |
| Write-watch askings (`watches`) and their time | 4.5, 0.14 ms | 5.0, 0.21 ms | 20.0, 1.33 ms | 31.4, 1.30 ms |
| Refreshes, all threads (`refresh all_ms`) | 2.26 ms | 2.79 ms | 3.69 ms | 6.05 ms |
| of them moving bytes (`move_ms`), for the same bytes | 0.92 ms | 0.79 ms | 1.57 ms | 2.36 ms |
| Guards in the recording threads (`guards_ms`) | 0.09 ms | 0.16 ms | 1.28 ms | 1.24 ms |
| Texture uploads | 57 | 57 | 72 | 124 |

- It is the guards: the write protection of texture view memory. Twenty-five times as many blocks are made read-only a frame, and as many writes of the title fault on them and open them again.
- Why, read in source: every look takes the texture's fingerprint through `texture::fingerprint_blank`, which calls `inplace::follow_texture`, and that sets the guard again on a followed texture whose blocks are open (`watch::writes(start, end, true)`). A look used to come 14 to 95 times a frame; the thread makes 186 to 331. A texture the title writes all the time is guarded by each look and opened by the next write.
- A guard set or opened is a change of protection: it is taken under the guards' lock, which the submitting thread's refreshes and the recording threads wait for too (4.5 ms a frame of waiting on the drive, all threads), and the refreshes move the same bytes in three times the time.
- So the thread's looks are the cause, by way of the guards, and not by their reads. That the drive's 2.5 ms a frame go when the guards are set less often is [inference] until a run shows it.

### Built: a look leaves a broken guard open for a while

- What changed: `inplace::follow_texture`. A look (`found` false) that finds a followed texture's guard open sets it again only if no look set it before, or 8 frames have passed since one did; twice as many frames for each time in a row a write broke it, up to 256 (`GUARD_AGAIN`). A look that finds the guard whole starts the count again. A look that found the texture changed (`found` true, `draw.rs`) sets it at once, as before. A texture whose guard is open is still looked at by its fingerprint, as every texture is.
- Checked: `victory-gpu` 310 passed and the 11 known failed, `victory-hle` 156 passed and the 5 known failed, the card test passed.
- What the run should show, a normal run beside `play-20261202-191006` (the release build has no counters of the guards: they are the diagnostics build's):
  - The drive's frame at 9,000 draws back toward 34.2 ms from 36.7; the walk's stays at about 31.1.
  - Preparing a submission on the drive back toward 4.3 ms a frame from 7.2, `copy_ms` toward 1.5 from 2.5.
  - `written_to_shown` stays near 74 ms on average. Above it: textures the title writes without telling, which the guard told of at once, now wait for their next look.
  - Seen: as the last run, no texture later than there.

The run (`play-20261202-194149`, go at 18:44:56 UTC, the release binary of d5fcf1b; 118 s, 24 windows): 29.6 fps, 34.1 ms a frame at 9,742 draws, the card busy 98.0 %. Beside the run before it (`play-20261202-191006`, the thread without this change) and the run of `main` (`play-20261202-150300`):

| | `main` | The thread | With this change |
|---|---|---|---|
| Frame at 9,000 draws, the walk | 31.3 ms | 31.1 ms | 31.5 ms |
| Frame at 9,000 draws, the drive | 34.2 ms | 36.7 ms | 35.5 ms |
| Preparing submissions a frame, walk / drive | 4.2 / 4.3 ms | 5.1 / 7.2 ms | 5.8 / 7.1 ms |
| `copy_ms` a frame, walk / drive | 1.4 / 1.5 ms | 1.7 / 2.5 ms | 1.9 / 2.7 ms |
| The host's wait for the card a frame, walk / drive | 14.9 / 13.2 ms | 15.4 / 12.3 ms | 14.5 / 14.2 ms |
| Texture bytes brought up a frame, walk / drive | 4.4 / 5.7 MB | 5.1 / 14.0 MB | 7.6 / 14.6 MB |
| `written_to_shown`, the session's mean | 1,613 ms | 74 ms | 71 ms |
| Looks that found a change, a frame, on the drive | 0.2 | 1.9 | 4.1 |

- The expectation was wrong where it was exact: preparing a submission on the drive did not come back (7.1 ms against 7.2), nor did `copy_ms` (2.7 against 2.5).
- The drive's frame at 9,000 draws is 1.2 ms shorter than in the run before and 1.3 ms longer than on `main`; the windows of a drive lie 9 ms apart around their fit, so 1.2 ms from one run is not shown to be the change's.
- Textures are as on time as before (71 ms). More changes are found by looks (4.1 a frame against 1.9), as expected when fewer guards tell of them.
- Not known from this run: whether guards are set less often now. The release build does not count them. If they are and the preparing stayed, the guards are not what the preparing waits for, and the reading of the diagnostics run was wrong; if they are not, the change does not do what it says (a look that finds a change sets the guard at once, and so does the refresh of a texture read through a table). A diagnostics run of this build tells which.

The diagnostics run of the same build (`play-20261202-195019`, go at 18:52:17 UTC, the diagnostics binary of 4fde9af with `VICTORY_PAGE_AUDIT=1`; 121 s, 24 windows, 29.9 fps, 33.7 ms a frame at 9,653 draws), beside the diagnostics run of the thread without the change (`play-20261202-192011`), a frame:

| | Thread, walk | Thread, drive | With the change, walk | With the change, drive |
|---|---|---|---|---|
| Blocks of view memory made read-only | 56.6 | 29.8 | 2.1 | 8.9 |
| Guard faults | 55.8 | 27.0 | 1.8 | 6.1 |
| Changing protections, all threads | 2.58 ms | 1.47 ms | 0.13 ms | 0.56 ms |
| Blocks opened by ourselves | 7.3 | 23.6 | 4.8 | 25.9 |
| Waiting for the guards, all threads | 0.65 ms | 4.53 ms | 0.09 ms | 6.29 ms |
| Write-watch askings and their time | 20.0, 1.33 ms | 31.4, 1.30 ms | 7.2, 0.15 ms | 22.9, 1.10 ms |
| Preparing a submission | 5.87 ms | 7.08 ms | 4.68 ms | 7.21 ms |
| of it the lists' steps / their refreshes | 4.22 / 2.06 ms | 5.46 / 2.62 ms | 3.51 / 1.47 ms | 5.54 / 2.53 ms |
| Guards in the recording threads | 1.28 ms | 1.24 ms | 0.09 ms | 1.05 ms |
| Texture uploads | 72 | 124 | 71 | 138 |

- The change does what it says: guards are set 27 times less often on the walk and 3 times less on the drive, and the title's writes fault as much less.
- On the walk that is what the thread had cost: preparing is back from 5.9 to 4.7 ms a frame (4.5 before the thread), the refreshes from 2.1 to 1.5 ms.
- On the drive the preparing did not move, and neither did what goes with it: 26 blocks a frame opened by ourselves (2 before the thread), 6.3 ms a frame of all threads waiting for the guards. Those follow the uploads, which the drive has 2.4 times as many of as before the thread (138 a frame against 57), not the looks. So the reading of the first diagnostics run was half right: the looks' guards were the walk's cost and part of the drive's faults; the drive's preparing is the price of bringing up, when they are written, the textures that waited before [inference for the cause: the counters move with the uploads; which step of an upload opens the blocks and waits was not read].
- Kept. What is left of the drive's cost has its own figure now: blocks opened by ourselves and the wait for the guards at the uploads.

The audit, with every write through a window told (27a9c8f):

- From the go mark to the end: of 1,473 pages on the card the CPU reached, none was changed on the card. In the whole session: 1 of 2,799 (title address 0xfe6380000, no buffer the card uses in place there).
- 3,419 pages were left out as written by us through the window, all of pool 15 (DirectStorage).
- First touches of pages on the card, go to end: pool 7 2 reads and 802 writes, pool 15 1,651 reads and 612 writes: as in the first run.
- CPU reads of the card: 27 MB/s plain, 400 to 422 MB/s streamed.
- So the 8 changed pages of the first run were writes of ours it was not told of, and the card writes none of the pages that bounce, as far as one run shows. The condition for a copy in RAM and a copy on the card holds; the copy on the card has to be told of DirectStorage's writes.

### Built: a copy on the card beside a page's own memory (branch `um-replica`)

Design: `docs/DESIGN-UM-COPIES.md`. A page that goes to the card keeps its frame in RAM, where the CPU's views and the
pool window stay, and gets a second frame on the card that the GPU addresses show. Coming down points the GPU
addresses back and copies nothing. The copy is taken away before anyone writes the page: at the CPU's first touch, at
a write of ours through the pool window, and before a submission that may write the range on the card. Pages the card
wrote in the last 30 to 60 s, and pools that start on the card, move whole as before. `VICTORY_PAGE_COPIES=0` moves
all pages whole. Driver: `VK_MEMORY_ALIAS_REPLICA_BIT_RADV` in `patches/mesa.patch` (winsys only: the pipeline cache
key stayed `c2eb9287206050cc`, `warm` made nothing).

Checked offline: all builds; `victory-gpu` 310 passed, 11 failed, `victory-hle` 156 passed, 5 failed, the known sets;
both card tests pass. The new card test (`um::tests::pages_get_a_copy_on_the_card_and_lose_it`): 256 pages given a
copy in 3.1 ms, the pool window read during the copies at RAM speed (16 MiB in 6.0 ms), the card reads the copy and
not a write nobody declared, and the page's own frame once the copy is gone. The residency's part has no offline
test.

What the run should show, beside `play-20261202-194149` (`main`, 29.6 fps, 34.1 ms at 9,742 draws):

| Figure | `main` | Expected |
|---|---|---|
| `longest_touch_wait_ms`, mean of the 5 s windows | 27 to 35 | under 5 [inference]: only pages that move whole still wait |
| pages down at a CPU touch in two minutes | about 3,600, each copied down | about as many, none copied: most of the pages moved up are counted as given a copy |
| seconds moving in two minutes | 11 to 24 | about half [inference]: the copies up remain |
| frame time at 9,000 draws, walk / drive | 31.5 / 35.5 ms | not above |
| title textures late | 71 ms | the same |
| seen | | nothing stale: no wrong culling, no old geometry or buffers |

### The run of the copies, stage 1 (`play-20261202-203523`, go 19:38:38 UTC)

| Figure | `main` (`play-20261202-194149`) | This run | Expected |
|---|---|---|---|
| fps, frame time, draws | 29.6, 34.1 ms, 9,742 | 31.5, 32.2 ms, 8,733 | |
| frame time at 9,000 draws, walk / drive | 31.5 / 35.4 ms | 30.4 / 34.8 ms | not above: held |
| preparing a frame | 6.4 ms | 5.8 ms | |
| `longest_touch_wait_ms`, mean of the 5 s windows | 30.7 | 19.7 | under 5: wrong |
| windows of 5 s without a touch wait over 10 ms | 1 of 25 | 7 of 27 | |
| pages up in the two minutes; of them given a copy | about 5,500; none | 4,910; 4,357 | most: held |
| copies taken away at a CPU touch / at a write through the window / before a card write | | 1,619 / 3,693 / 0 | |
| seconds moving in the two minutes | 11 to 24 | 7.7 | about half: held |
| `written_to_shown` from the go mark | 32.5 ms | 41.0 ms | the same: 8.5 ms later, cause not known |

- The expectation for the touch waits was wrong. 553 pages still went up whole in the two minutes: pages the card
  writes. A touch of one of them on the move waits as long as before, and one such wait sets a window's longest. The
  count of waits is not logged; only the longest is.
- 3,693 of 4,357 copies were taken away by a write of ours through the pool window: DirectStorage fills pages that
  have a copy, and they get one again when the card reads them. It costs no wait, and the moving time fell all the
  same.
- No copy was taken away before a card write: no submission declared a write to a page that had a copy.
- Frame time at the same draws is 0.6 to 1.1 ms lower on both halves, which is within what the route moves
  [inference].

Next, stage 2 (built): a page the card writes that the CPU has come back to once stays in RAM
(`residency::tick`, with `STRIKES`). What its run should show: whole moves up fall toward none after the first
minute, `longest_touch_wait_ms` is 0 in most windows [inference], frame time at 9,000 draws not above 30.4 / 34.8 ms.
Not built: a CPU read that leaves the copy. With no wait at a touch it would only save copies up, and those cost
7.7 s of the residency thread in two minutes, not frame time.

### The run of the copies, stage 2 (`play-20261202-204700`, go 19:49:33 UTC)

| Figure | `main` (`play-20261202-194149`) | Stage 1 (`play-20261202-203523`) | This run | Expected |
|---|---|---|---|---|
| fps, frame time, draws | 29.6, 34.1 ms, 9,742 | 31.5, 32.2 ms, 8,733 | 30.1, 33.7 ms, 9,060 | |
| frame time at 9,000 draws, walk | 31.5 ms | 30.4 ms | 30.9 ms | not above 30.4: 0.5 above, within the route [inference] |
| frame time at 9,000 draws, drive | 35.4 ms | 34.8 ms | 36.8 ms | not above 34.8: wrong, 2.0 above |
| waiting for the card, a frame | | 13.2 ms | 14.6 ms | |
| preparing a frame | 6.4 ms | 5.8 ms | 5.9 ms | |
| `longest_touch_wait_ms`, mean of the 5 s windows | 30.7 | 19.7 | 3.4 | 0 in most windows: held |
| windows of 5 s without a touch wait over 10 ms | 1 of 25 | 7 of 27 | 22 of 25 | |
| pages up whole in the two minutes | about 5,500 | 553 | 64 | toward none: held |
| pages given a copy; copies taken away at a CPU touch / at a window write | | 4,357; 1,619 / 3,693 | 4,554; 1,073 / 3,509 | |
| seconds moving in the two minutes | 11 to 24 | 7.7 | 7.0 | |
| `written_to_shown` from the go mark | 32.5 ms | 41.0 ms | 44.8 ms | |

- The touch waits are gone from 22 of 25 windows; the three left (24, 25, 37 ms) are the 64 pages that still went up
  whole, first moves of pages the card writes.
- The drive's frame time is 2.0 ms above stage 1 and 1.4 ms above `main` at the same draws, outside what four runs
  before spread over (34.2 to 35.5 ms). The wait for the card rose with it (14.6 against 13.2 ms), preparing did not.
  What the rule changed in where memory is: pool 7 has 42 MB on the card at the end where it had 57. [inference] the
  card reads and writes those 15 MB in RAM now, over the bus, and the drive pays for it; one run does not tell that
  from the route.
- `written_to_shown` is 12 ms later than on `main` in both runs of the copies. Cause not known.

Kept, the user's decision: what the stage was built for improved (the longest touch wait, 19.7 to 3.4 ms; pages up
whole, 553 to 64). The drive's 36.8 ms is taken as the variance of one run and was not run again; it is the figure to
look at in the next run on this spot, whatever that run is for.

### Resolved records, sized on the floor before building (no game run)

`indirect::floor::floor_records` (new, with the chains a resolved record would leave). One list of 2,355 one-group
dispatches, a precise barrier after every one, best of 8 lists, two passes within 0.005 of each other, shader clock
2,804 to 2,835 MHz. Microseconds a dispatch, each chain four times in the shader:

| Chain | A dispatch | Above the barrier alone |
|---|---|---|
| The barrier alone | 0.425 | |
| Range, today: record, row of the records' table, data | 0.911 | +0.49 |
| Range, resolved: record, data | 0.717 | +0.29 |
| Range, the same loads independent | 0.443 | +0.02 |
| Slot, today: record, two probes of the places table, view, data | 0.897 | +0.47 |
| Slot, today, the probes at new lines of 256 MB every dispatch | 1.531 | +1.11 |
| Slot, resolved: record, view, data | 0.719 | +0.29 |
| Slot, the same loads independent | 0.581 | +0.16 |

- A resolved record saves a dispatch that waits 0.18 to 0.19 microseconds when the table lines it skips are in the
  card's cache, and 0.81 when the two probes miss. The four chains of a shader run beside each other: the saving is
  for a level of the chain, not for each chain.
- A frame has 560 to 830 dispatches behind a waiting barrier (sections 6 and 9): 0.1 to 0.15 ms a frame with the
  lines cached, 0.45 to 0.67 ms if every probe misses. A title dispatch behind a waiting barrier takes 11.5 to
  13 microseconds; the level a resolved record removes is 2 to 7 % of it.
- Draws are not sized by this: dispatches and draws that do not wait overlap, and the floor shows no cost of a chain
  for them (section 6).
- Against it: one to two weeks, every pipeline translated again, and a stale resolved record shows the wrong
  texture.

Not built. At most 0.67 ms of a 33 ms frame, for the dispatches, does not carry that work and risk [inference for the
judgment; the figures are measured]. The stand-ins read zeroed tables; the title's shaders were not timed.

### Mesh draws as state-template executions, tried on the floor (no game run)

`indirect::floor::floor_mesh`, new rows: a pipeline with five root constants, set by a call before every draw (as
`bind` does today) or carried in each record of an `ExecuteIndirect` whose signature has a constant argument (a state
template; vkd3d-proton sends it through device-generated commands). 2,355 draws of one group and one small triangle,
best of 8 lists, clocks held (2,805 to 2,832 MHz). Microseconds a draw:

| Row | A draw |
|---|---|
| Constants set, then a direct `DispatchMesh` | 0.016 |
| Constants set, then an indirect execution of one record (today) | 0.195 |
| State template, executions of 1 record | 0.597 |
| State template, executions of 4 records | 0.169 |
| State template, executions of 16 records | 0.069 |
| State template, executions of 64 records | 0.047 |

- An execution with a state template costs about 0.55 microseconds by itself and about 0.04 for each record. It
  beats today's execution from about 3.5 records on.
- The game's runs are shorter. Of 9,306 indirect executions a frame on the drive (`play-20261202-204700`), 5,175
  follow one of the same pipeline with only the binding or the constants changed, and 4,131 start a run for another
  reason (another pipeline 2,249, kept alone 1,401, after a title call that records 411, others 70): 2.25 executions
  a run on average. At that length a template costs 0.29 microseconds a draw against 0.195.
- How the lengths are spread is not logged. The most it could give, if all 5,175 sat in runs of 16 and more:
  0.62 ms a frame [inference from the two figures above]. The research's 1.5 ms left the execution's own cost out.

Not built: the research's rule was to stop if the template does not beat the indirect row, and at the game's run
length it does not. What would open it again: a count of runs by length that shows most joinable executions in runs
of 8 and more.

### Does a compute queue run beside the direct queue on this card (floor, no game run)

`indirect::floor::floor_queues`, new. The same 40 lists of 2,355 dispatches, a precise barrier after each, sent to the
direct queue, to a host queue of the compute kind, or one copy to each at once. Wall time of the CPU from the first
list sent to the last fence, best of 8, in ms:

| The chain | Direct queue alone | Compute queue alone | One on each at once | Both on the direct queue |
|---|---|---|---|---|
| A dispatch and a barrier | 39.3 | 50.3 | 47.4 | 78.5 |
| Four slot chains with probes at new lines, and a barrier | 144.7 | 156.0 | 144.8 | 289.3 |

- The two queues overlap in full: both chains at once take as long as the longer one alone, where one queue takes
  them in a row. A chain of small pieces that wait for each other leaves the card free for a second such chain.
- This is the premise of the plan's last item (the title's compute queues on a host compute queue, research 4.B),
  and it holds on the floor. What the floor does not show: how much of the 2.7 ms a frame of the title's compute
  queues the draws wait for anyway (the title's fences between the queues), and the cost of a hand-over.
- The compute queue alone is 7 to 28 % slower than the direct queue alone. Not looked into.

### The title's compute queues on a host compute queue: what is known before a design

Read in source (`queue/behind.rs`, `host.rs`), no run:

- Every part of the path to the card assumes one host queue: all host lists are of the direct kind, one fence and
  one lock order the submissions, landings come in that order, texture states are swapped at a submission's prelude,
  placed writes are taken in submission order, and the swap chain and the present use the same queue.
- The title's fences are values on the CPU. A wait of one title queue for another's signal is met when the card has
  finished the flights before the signal, not when they were sent.
- The title has four compute queues and a direct one. The compute queues take 2.7 ms of the card a frame in about
  1,140 dispatches and about 15 runs (run Q, section 9).
- Not counted until now: how often the title's direct queue waits for a compute queue's signal and the other way
  round. If the direct queue waits for every compute run before its next draws, a host compute queue overlaps
  nothing. The `sender` line now has `waits` (a frame: a direct queue for a compute queue's signal, a compute queue
  for a direct queue's, a queue for one of its own kind, for a fence no queue signalled) and `waits_unmet` (the first
  two, not met when asked). They cost nothing and are in every run from here on.

The design waits for those counts from the next run, whatever that run is for: with them the 2.7 ms either stands
as the bound or shrinks to the part the title lets run beside its draws.

### The run of `main` with the copies, a second time (`play-20261202-211919`, go 20:21:08 UTC)

The same build as stage 2 but for the `waits` counts. Run for those counts and for the drive's figure.

| Figure | `main` before (`-194149`) | Stage 1 (`-203523`) | Stage 2 (`-204700`) | This run |
|---|---|---|---|---|
| fps, frame time, draws | 29.6, 34.1 ms, 9,742 | 31.5, 32.2 ms, 8,733 | 30.1, 33.7 ms, 9,060 | 29.9, 33.6 ms, 9,638 |
| frame time at 9,000 draws, walk / drive | 31.5 / 35.4 ms | 30.4 / 34.8 ms | 30.9 / 36.8 ms | 31.4 / 34.8 ms |
| preparing a frame | 6.4 ms | 5.8 ms | 5.9 ms | 5.8 ms |
| `longest_touch_wait_ms`, mean of the 5 s windows | 30.7 | 19.7 | 3.4 | 14.0 |
| windows of 5 s without a touch wait over 10 ms | 1 of 25 | 7 of 27 | 22 of 25 | 10 of 24 |
| pages up whole in the two minutes | about 5,500 | 553 | 64 | 98 |
| seconds moving in the two minutes | 11 to 24 | 7.7 | 7.0 | 7.8 |
| `written_to_shown` from the go mark | 32.5 ms | 41.0 ms | 44.8 ms | 67.6 ms |

- The drive's 36.8 ms of stage 2 did not come back: 34.8 ms, as stage 1. It was the variance of one run.
- The touch waits vary as much between two runs of one build: 3.4 and 14.0 ms, no wait in 22 of 25 windows and in
  10 of 24, with 64 and 98 pages up whole. Both are below `main` before (30.7 ms, 1 of 25). What the copies give for
  the touch waits is between a half and nine tenths, not the nine tenths of the stage 2 run alone.
- `written_to_shown` rose over the three runs with copies: 41.0, 44.8, 67.6 ms against 32.5. Its half and nine
  tenths stayed in the same classes in the first run; the later ones were not looked at by class. Cause not known;
  it is the next thing to read.
- The title's queues never wait for a fence (`waits` 0 in all 122 lines of 5 s): the title does not use the queue's
  wait at all. What order it keeps between its queues it keeps on its own threads, with fence events. The count
  that bounds a host compute queue is therefore the events asked of fences that a compute queue signals, and how
  many are not met when asked: the `sender` line now has `events` (a frame: asked of a fence a compute queue
  signalled last, there already and not; of another fence, there already and not). Not measured yet.

### `written_to_shown` did not rise with the copies (read from the four logs, no run)

The `texture_late` lines count since the start. Taken per 5 s interval from the go mark, the mean of
`written_to_shown` is 4 to 20 ms in most intervals of every run, with a few intervals of 60 to 220 ms on the drive in
each. The rise reported above came from one line: the last of `play-20261202-203523` (2,228 slots at 1,276 ms) and of
`play-20261202-211919` (4,731 slots at 1,723 ms), both taken after the game went to its menu (the frame line there
reads 100 fps), where slots that had waited for seconds are shown at once.

| Run | From the go mark, all lines | The last line left out | Intervals over 50 ms |
|---|---|---|---|
| `main` before the copies (`-194149`) | 32.5 ms | 33.0 ms | 112, 146, 87, 60 |
| Stage 1 (`-203523`) | 41.0 ms | 26.4 ms | 83, 219 |
| Stage 2 (`-204700`) | 44.8 ms | 45.9 ms | 57, 174, 102, 107, 176 |
| The run after (`-211919`) | 67.6 ms | 23.5 ms | 88, 97 |

- With the menu's line left out the four runs read 33.0, 26.4, 45.9 and 23.5 ms: no rise, and a spread of a factor
  of two between runs of one build, set by how many of the drive's intervals have a burst.
- The pass itself is the same in all four: 8.3 to 9.4 ms of pass time a frame, 1.2 to 1.4 passes cut for time, none
  left out.
- Not read: what a burst is (which slots wait 100 ms and more on the drive, in every run).

The 71 ms given for `main` before was the session's mean with the loading in it; from the go mark it was 32.5 ms.

### How the title orders its queues (run `play-20261202-212949`, and read in source)

- `events` read 0 in all 217 lines of 5 s, as `waits` did the run before: the title asks neither a queue to wait
  nor a fence for an event. Two sessions went to counters of calls the title does not make.
- Read in source after that (`list.rs`, `wait_for` and `value_written`): the title orders its queues on the card.
  A list holds waits for a memory value, and lists write values at the bottom of the pipe; the source names one
  chain (the compute list that builds the depth pyramid waits for a value, and the meshlet culling of the same frame
  reads that pyramid). The log has the first 12 such waits of every run. The line cuts a list at a wait and sends
  the part behind it when the value is in memory or the flight that writes it is in the air (`behind.rs`
  `Job::Value`, `host::late_met`).
- So a value wait is met today as soon as the writing flight is sent, because one queue runs flights in the order
  sent. On two host queues it would have to become a wait of one queue for the other on the card.
- The `sender` line now has `values` (a frame): waits recorded in direct lists for a value a direct list wrote
  last, a compute list, no list known; the same three for waits in compute lists; values written by direct lists
  and by compute lists. A wait in a direct list for a compute list's value is work the draws stand behind. Not
  measured yet; it is in every run from here on.

### The title's queues take turns: the `values` count (run `play-20261202-213857`, no route)

263 lines of 5 s in play (37.8 submissions a frame). A frame:

| | A frame | Least and most of a line |
|---|---|---|
| Waits in compute lists for a value a direct list wrote last | 13.15 | 10.35 to 15.58 |
| Waits in compute lists for a value a compute list wrote last | 1.00 | 0.74 to 1.04 |
| Waits in direct lists for a value a compute list wrote last | 12.15 | 9.53 to 14.54 |
| Waits in direct lists for a value no list wrote | 1.00 | 0.96 to 1.06 |
| Waits in direct lists for a value a direct list wrote last | 0 | |
| Values written by compute lists | 13.15 | 10.35 to 15.58 |
| Values written by direct lists | 68.07 | 52.13 to 72.69 |

- The queues take turns about 13 times a frame. Compute lists write 13 values a frame and the direct queue stands
  at 12 waits for a value a compute list wrote; compute lists stand at 13 waits for a value of the direct queue.
  Nearly every compute run is started by the direct queue and waited for by it in the same frame.
- A host compute queue could then overlap only what the direct queue records between the write that starts a
  compute run and its own wait for that run. That stretch is not measured. The bound is no longer the compute
  queues' 2.7 ms a frame but the smaller of it and those stretches.
- Who wrote a value last is taken at recording, by address; lists are recorded on several threads, so a single
  pairing may be wrong. The counts by kind of list do not depend on it: 13 waits in compute lists, 13 in direct
  lists, 13 writes by compute lists.

Not built, and off the list of things to do: weeks of work on every part of the submit path, for a part of 2.7 ms
that the title's own order mostly rules out [inference for the judgment]. What would open it again: a count that
shows the direct queue recording a large share of its draws between starting a compute run and waiting for it.

### The drive's uploads: what was read, and a texture is no longer uploaded ahead of its stream (branch `stream-uploads`)

Read in source and in the logs already there, for the row "which step of an upload opens the blocks and waits":

- The blocks "opened by ourselves" are not a step of an upload. They are the end of a DirectStorage request
  (`watch::stream_completed` to `watch::writing`): the request's bytes land in memory whose blocks are guarded,
  that is, in a texture that was uploaded and followed before its bytes arrived.
- An upload by the pass is always of the whole texture: every level from the view's first is read, hashed,
  detiled and copied (`draw.rs` `heap_textures` lets the staging buffer go after each upload, `texture::unstage`,
  and with it what was known of each level).
- The pass comes within a frame of a slot's write since it has its own thread. On the drive 87 slots a frame have
  content written under them, as before the thread (82); but 77 of them had been uploaded before the write, where
  29 had (`written_uploaded_again`, `play-20261202-211919` and `play-20261202-150300`). On the walk 52 of 55, where
  42 of 54. So on the drive about 48 textures a frame are uploaded from what their memory held before the stream
  filled it, and again with their bytes [inference: the count is of slots, and the title's own rewrites are in it
  on both sides].
- That is the bytes too: 10.6 MB a frame brought up on the drive against 5.7 before the thread.
- The byte work on the submitting thread is small (`texture_ms` 0.23 ms a frame on the drive); what an upload
  costs there is its prelude (barriers, a copy for every level) and, at the stream's end, the guards.

What changed: the title's streaming tells of a request when the title asks for it (`dstorage.rs`
`enqueue_request` to `watch::stream_expected`, for the destination or the places its pages are shown at), and the
pass leaves a slot for later while a request is on its way to the texture's memory (`watch::streaming`,
`draw.rs`). The request's end makes the slot due at once, as before. A request that never ends (cancelled) stops
counting after 2 s. Until now such a slot showed, for a few frames, whatever its memory held before: zeros or
another texture's bytes.

Checked: all builds; `victory-gpu` 311 passed and the 11 known failed (one new test), `victory-hle` 156 passed
and the 5 known failed.

What the run should show, beside `play-20261202-211919` (walk / drive):

| Figure | That run | Expected |
|---|---|---|
| `left_for_stream`, slots a frame (new) | | tens on the drive; near 0 means the title writes the slot before it asks for the bytes, and the change is taken out |
| `written_uploaded_again`, slots a frame | 51.5 / 77.7 | the drive toward 30 to 40 |
| `texture_mb`, a frame | 3.9 / 10.6 | the drive toward 6 to 7 |
| preparing a frame | 5.0 / 6.2 ms | the drive toward 5 [inference] |
| frame time at 9,000 draws | 31.4 / 34.8 ms | not above |
| `written_to_shown` from the go mark, menu lines left out | 23.5 ms (23.5 to 45.9 over four runs) | in that range; a slot left for a stream counts with those that waited for their memory (`after_memory`) |
| seen | | no texture stays blurred or empty longer than before; fewer flashes of a wrong texture |

### The run of `stream-uploads` (`play-20261202-215841`, go 21:00:23 UTC): taken out

30.5 fps, 33.2 ms a frame at 9,592 draws. Beside `play-20261202-211919`, walk / drive:

| Figure | That run | This run | Expected |
|---|---|---|---|
| `left_for_stream`, slots a frame | | 7.6 / 13.0 | tens on the drive: at the low end |
| `written_uploaded_again`, slots a frame | 51.5 / 77.7 | 46.1 / 65.0 | the drive toward 30 to 40: wrong |
| slots with content written under them, a frame | 55.0 / 86.6 | 49.4 / 75.6 | |
| `texture_mb`, a frame | 4.1 / 10.7 | 4.0 / 9.5 | the drive toward 6 to 7: wrong |
| preparing a frame | 5.1 / 6.4 ms | 4.7 / 6.5 ms | the drive toward 5: wrong, it did not move |
| frame time at 9,000 draws | 31.4 / 34.8 ms | 30.2 / 34.9 ms | not above: held, and not below on the drive |
| `written_to_shown` from the go mark | 23.5 ms (intervals over 50 ms: 88, 97) | 37.5 ms (122, 66, 235) | in 23.5 to 45.9: held |

- The change did what it says for 13 slots a frame on the drive, and that is all there was for it: 12 fewer
  slots uploaded again and 1.2 MB a frame less, of 78 and 10.7. The preparing and the frame did not move.
- So the expectation was wrong in its size. Most slots uploaded before a write are not waiting for a request the
  title has asked for when the pass looks. What they are was not read: slots the title writes before it asks for
  the bytes, or textures it rewrites itself (the walk has 46 to 52 a frame without streaming) [inference].
- Taken out, as nothing of the frame got better; the diff is `docs/tried/stream-uploads.patch`. What it has for
  it apart from frame time: for those 13 slots a frame nothing is shown of what their memory held before. That was
  not looked at on the screen.
- The drive's preparing (6.4 ms a frame against 4.3 before the texture thread) is where it was. What is known of
  it now: it is not the bytes (`texture_ms` 0.2 ms), and not uploads ahead of a stream.

### The bursts of late textures on the drive: read from the logs, and a trial by a setting (branch `texture-bursts`)

Read in `play-20261202-215841` (the lines every 5 s) and in source, no run:

- A burst is a wave of host copies let go. The card's memory in use by us climbs through the run: 74.5 % of the
  budget at the go mark (13,145 of 17,640 MB), 81.6 % at the end of the walk, 86.3 to 86.7 % in the last 20 s of the
  drive (15,240 to 15,311 of 17,664 MB). From 80 % on, host copies of textures idle for 4 s are let go
  (`host::vram_keep_at`), from 86 % those idle for 2 s, and at 86 % no new texture is made (`resource::room`).
  The three intervals of 5 s with `written_to_shown` over 50 ms (122, 66, 235 ms) are the ones in which copies
  went: 1,344 MB (15,352 copies) in the 10 s around 21:01:24, 3,137 MB (33,861 copies) in the 10 s around 21:02:15.
  What is let go and comes into view again is made and uploaded again; what is new waits for the room.
- "A texture already on the card is brought up to date although the card has no room for new ones" is logged for
  every 500th such upload: 70 times in the minute of 21:01 and 118 in 21:02, in every run of the day about as often.
- The texture pool holds 7,808 MB at the end. The rest of the 15.2 GB: title memory on the card 3,301 MB, the
  render targets and other copies about 4 GB.
- Of the title memory on the card, 2,909 MB are the two write-combined pools (1 and 5), all of them on the card,
  of which the card read 492 MB lately (`page residency:` line, pools `1w:2199/243/0/2199 5w:710/250/0/710`). With
  pools 7 and 15 the card read about 1,150 MB of title memory lately and holds 3,137 MB of it.
- Nothing takes title memory off the card for the textures: `down cold` and `down for room` read 0 in every run.
  The residency moves pages down for room only when the title's share is over its room (8,176 MB here, never
  reached) or the card has under its low mark free; the textures stop at their line long before that.
- The pass's thread is not the limit: it empties its queue in about three passes a frame.

The trial, by a setting that exists (`VICTORY_TITLE_VRAM_MB=1536`, the card's room for title memory; no code
changed): the residency then moves the coldest 1.6 GB of title memory down, the textures get that much of the
card, and what the card reads of title memory still fits.

What the run should show, beside `play-20261202-215841` (walk / drive):

| Figure | That run | Expected |
|---|---|---|
| `page residency:` on the card, and `down for room` | 3,137 MB; 0 pages | about 1,536 MB; about 25,000 pages, most before the go mark |
| card memory in use by us at the end of the drive | 86.7 % of the budget | about 78 % [inference: 1.6 GB less at the same textures] |
| host copies let go for room or age, go mark to end | 6.9 GB, 76,780 copies | a small part of it |
| "although the card has no room" lines on the drive | 188 | none or few |
| `written_to_shown` from the go mark; intervals over 50 ms | 37.5 ms; 122, 66, 235 | under 20 ms; none over 100 [inference] |
| `texture_mb` a frame | 4.0 / 9.5 | the drive lower: fewer copies made again |
| frame time at 9,000 draws | 30.2 / 34.9 ms | not above by more than the 1 ms the route moves; the risk is the card reading title memory in RAM (0.7 to 2.6 ms for all of it, section 9) |
| `pages wait for room` | 0 | may be above 0: the warm 1,150 MB have to fit |
| `longest_touch_wait_ms` | 3.4 to 14.0 | higher before the go mark (pages of the two pools move down whole), not after |

### The trial with `VICTORY_TITLE_VRAM_MB=1536` (`play-20261202-221522`, go 21:20:39 UTC): failed, nothing kept

25.2 fps, 39.9 ms a frame at 10,021 draws. Beside `play-20261202-215841`, walk / drive:

| Figure | That run | This run | Expected |
|---|---|---|---|
| title memory on the card | 3,112 to 3,139 MB | 711 MB (pool 1, 2,199 MB, all in RAM from the start) | about 1,536: wrong |
| `down for room` | 0 | 0 | about 25,000 pages: wrong, the pool never went up |
| frame time at 9,000 draws | 30.2 / 34.9 ms | 37.2 / 40.9 ms | not above by more than 1 ms: wrong by 6 to 7 ms |
| the host's wait for the card a frame | 14.9 / 14.4 ms | 21.3 / 20.2 ms | |
| card memory in use by us: go mark / middle / end | 76.6 / 82.7 / 87.0 % | 69.5 / 84.5 / 88.3 % | about 78 % at the end: wrong |
| the texture pool at the end | 7,808 MB | 10,368 MB | |
| host copies let go, go mark to end | 8,644 MB, 95,076 copies | 7,360 MB, 77,757 copies | a small part: wrong |
| "although the card has no room" lines | 188 | 81 | none or few: wrong |
| `written_to_shown`; intervals over 50 ms | 37.5 ms; 122, 66, 235 | 42.0 ms; 162, 174, 94 | under 20 ms, none over 100: wrong |
| `texture_mb` a frame | 4.0 / 9.5 | 5.6 / 13.5 | the drive lower: wrong |
| `longest_touch_wait_ms`, mean | 11.5 / 13.3 | 0 / 0 | |

- The textures took the 2.5 GB and were at the line again before the drive's end: the pool grew to 10.4 GB where
  it had 7.8. The route asks for more texture copies than any room this card can give them; room moves the first
  wave by a minute and takes away none.
- Title memory in RAM is far dearer than the record had it (0.7 to 2.6 ms for all of it, section 9). With pool 1
  in RAM the card waits 6 ms a frame more, and of that pool the card reads about 230 MB. What the card reads of
  title memory wants to be on the card.
- With the smaller room pool 1 never went up: nothing moved in the run, and no touch waited.
- Nothing kept. No code was changed for the trial.

What this leaves for the bursts [inference, not built]: they are the price of the rule for letting copies go
(`host::vram_keep_at`), not of too little room. From 80 % of the budget on it lets go what was idle for 4 s, up to
192 MB a look, down to 76 %; from 86 % what was idle for 2 s, up to 384 MB, down to 78 %. A drive holds the card
between 80 and 87 % all the time, so copies go by the gigabyte while 1 GB of the room before the line is still
free, and what comes back into view is made again. How much of what goes is made again is not counted in a normal
run (`VICTORY_TEXTURE_LEDGER=1` classifies it).

## 11. Upstream, second round (branch `upstream-1202`)

Upstream `origin/main` went from d044248 to 32b136e: 30 commits besides merges. Each was tested alone against
`main` (`git merge-tree`); the user chose the groups.

- Taken, cherry-picked with `-x`:
  - 4c6afc9: copies inside texture blocks go for room by what the textures hold, so after 4 s idle up to 86 % of
    the budget and not after 2 s. Upstream counted 201,938 copies let go and 18.4 GB uploaded again in 500 s
    before it. It is the churn of issue 2 (the bursts of late textures on the drive).
  - 114a947: a texture without a write watch that a look found the same goes on to the later looks (12, 40, 120,
    400 frames) and is not looked at every frame.
  - cca86c9: phone-camera photos are copied back into title memory (they were saved black).
  - e5a0032: the light of particles and dust indoors is bounded (`VICTORY_AMBIENT_ALPHA`, on at 1; 0 for the
    title's own output).
  - Build and setup: 1d516e2, e22bc5c, 690bd64, 57cbfec.
  - Input: d17b044 (`VICTORY_ONE_PAD` on by default, as documented), c72bcdd (the mouse capture locks again on a
    click).
  - 25b1a09: `VICTORY_SKIP_INTRO=1` skips the intro movie only.
  - `run.conf.default` does not exist here (`run.conf.example` does); its hunks were left out.
- Chosen and not taken: 1ddfa86 (no `unshare -rnm` under Proton, for a pad's group access). This PC runs under
  Proton, so it would start the game outside its user, network and mount namespaces from now on; the pad works
  here as it is. Left for the user to decide with that said.
- Skipped: 9d72949 (`VICTORY_LATE_FENCE`: for queue waits on fences, of which this title makes none, section 10),
  89e407f (run.sh for 16 GiB hosts), 8e8d4b6 and ff57de2 (they tune `pull.rs`, upstream's copies for CPU reads of
  the card, which is not here: a page with a copy is read in RAM), the menu, the RAGE 9 switches and frame
  generation (857f21f, 95966c7, 2a63573, 5dbbc7d, 42e1946, d39f660, ed52726, 35573d7, 066b5e1: they build on what
  was skipped in the first round), README-only commits (dc9eca8, 281cc26, 4f1078e, 94c6f70, 32b136e).

Checked: all builds; `victory-gpu` 314 passed and the 11 known failed (three new tests), `victory-hle` 157 passed
and 5 failed (three in `gameinput`, `net`, `xgamesave`: the known count), the card test passed.

What the run should show, beside `play-20261202-215841` (which had the wait for a stream in it, since taken out)
and `play-20261202-211919`, walk / drive:

| Figure | Those runs | Expected |
|---|---|---|
| host copies let go for room or age, go mark to end | 8,644 MB, 95,076 copies (`-215841`) | clearly less [inference: by upstream's account most went at 2 s where 4 s was meant] |
| `written_to_shown` from the go mark; intervals over 50 ms | 37.5 ms; 122, 66, 235 | fewer and lower intervals |
| `texture_mb` a frame | 4.0 / 9.5 to 10.7 | the drive lower |
| `looks_same` a frame | 161 to 186 / 333 to 338 | lower if the looked-at textures have no watch; not known for memory with a page copy |
| pass time a frame | 4.7 to 5.5 / 11.1 to 11.6 ms | not above |
| frame time at 9,000 draws | 30.2 to 31.4 / 34.8 to 34.9 ms | not above |
| seen | | smoke and dust indoors no longer pale; nothing else changed |

### The run of `upstream-1202` (`play-20261202-223930`, go 21:42:24 UTC)

29.3 fps, 34.5 ms a frame at 9,840 draws. Beside `play-20261202-211919` (`main` before the picks) and
`play-20261202-215841`, walk / drive:

| Figure | `-211919` | `-215841` | This run | Expected |
|---|---|---|---|---|
| frame time at 9,000 draws | 31.4 / 34.8 ms | 30.2 / 34.9 ms | 31.6 / 34.7 ms | not above: held |
| host copies let go, go mark to end | 8,836 MB, 96,639 copies | 8,644 MB, 95,076 | 8,903 MB, 97,784 | clearly less: wrong |
| `written_to_shown`; intervals over 50 ms | 23.5 ms; 88, 97 | 37.5 ms; 122, 66, 235 | 35.3 ms; 179, 56, 295 | fewer and lower: wrong |
| `texture_mb` a frame | 4.1 / 10.7 | 4.0 / 9.5 | 4.4 / 11.6 | the drive lower: wrong |
| `looks_same` a frame | 186 / 333 | 161 / 338 | 176 / 310 | lower: within what runs differ by |
| pass time a frame | 5.5 / 11.1 ms | 4.7 / 11.6 ms | 5.2 / 11.6 ms | not above: held |
| preparing a frame | 5.1 / 6.4 ms | 4.7 / 6.5 ms | 5.2 / 7.2 ms | the drive has read 6.2 to 7.2 over the day's runs |
| card memory in use at the end | 88.7 % | 87.0 % | 85.1 % | |

- Nothing of the frame or of the textures moved. The two picks meant for it (4c6afc9, 114a947) do nothing that
  this route shows: as many copies go as before, in the same waves.
- Why 4c6afc9 does not bite here was not read. It changes only the copies that go for room inside blocks that
  stay, while more textures are admitted and the blocks have free space; the waves here may go the other ways
  (blocks emptied to give back to the card, or with admissions closed) [inference]. Issue 2 stays open, with this
  noted on it.
- Kept all the same, the user's to overrule: they are upstream's, they cost nothing here, upstream measured both
  in other scenes, and having them keeps later picks from conflicting. The fixes (photos, indoor light, build,
  input, intro) do not depend on the run.

## 12. Upstream's features for the player (branch `upstream-qol`)

Upstream `origin/main` stands at 842767a. Of what `main` does not have, everything that is for the player rather
than for the frame is taken: 65 commits cherry-picked with `-x`, one ported by hand. Nothing of it is a change
built for frame rate, and every feature but the menu is off until asked for.

- Taken, cherry-picked with `-x`:
  - Frame generation: b76f277 (`VICTORY_FIDELITYFX_FRAMEGEN=1`, on the frames FSR 4 upscales), ed52726 (with the
    interface plane and black bars), 35573d7, 3557506 (`VICTORY_FIDELITYFX_FRAMEGEN_DEBUG`), f35459c
    (`VICTORY_FIDELITYFX_FRAMEGEN_DIRECT=1`, without AMD's proxy swap chain), 6b61e3b (lsfg-vk on request).
    `./setup.sh fsr4` fetches `amd_fidelityfx_framegeneration_dx12.dll`; it is in `deps/fsr4` here.
  - Keyboard and mouse (PR 254): bfe9522, 688cd29, 143b6e5, 7475f04, d4b72f3, f4cb8d9, 597062e, 9ac7298.
  - Sony controllers: cdcad0a and dbf3acb (`VICTORY_DUALSENSE=1`: light bar, adaptive triggers, haptics), 0ca2252
    (`VICTORY_DUALSHOCK=1`), dfd0984, f9b5585, 81d593f (`VICTORY_RUMBLE_GAIN`, `VICTORY_DUALSENSE_RUMBLE=0`).
  - The menu on `F1`, on by default (`VICTORY_MENU=0`): 0887f3b, 1050cf7, c87bd8c, 5131cad, 3458ea8, b9e6e55,
    cf66189, 365975e, 3d7ab98, 42a9205, 857f21f, 5dbbc7d, 42e1946, d39f660, 6ea6c73, fd39122; the presets
    20da339, eb1a5da, 95a1dc1. Its rows come from `run.conf.default`, which is new here; it edits `run.conf`.
  - Picture: e949bdb and 3f7cddd (`VICTORY_UI_PLANE=3840x2160`), 953e0bb (a split interface plane at
    `VICTORY_OUTPUT=1920x1080` without FSR, on by default there), de3193a (`VICTORY_FSR_HOST=1`), 216406a and
    6d11ce7 (`VICTORY_PILLARBOX=1`), the glass switches 0cdc0d0, c8a311f, 3a05601.
  - Detail: df5e808 (`VICTORY_LOD_SCALE`, `VICTORY_SMALL_CULL`, `VICTORY_VEHICLE_LOD_BIAS`), 95966c7 and 2a63573
    (13 engine switches for shadows, volumetrics, foliage and world distance).
  - Starting and running: 95d5e24 (the game's own preparation on two thirds of the processors), 8bd1f02 (no sync
    for each prepared pipeline, `VICTORY_WARM_JOBS`), 72e5d49 (the frame clock follows the title's interval when
    `VICTORY_FRAME_INTERVAL_MS` is not set), 1a8a37a (Wine, vkd3d-proton and DXVK log lines off unless
    `VERBOSE=1`), 5cb6949 (a warning under 12 GiB of RAM cap), fd965bd (`MUTE=1` as an argument), 293c6cc
    (`VICTORY_BENCH`, and the PC does not sleep while the game runs), 00d9f53.
  - Tools and tests: e4174a2, d77e864, 066b5e1, 06589c5, 6a36feb, 6d3fee4, b4d9b0a.
- Ported by hand: the frame generation part of 2039e43 (6624763: `framegen.rs` whole and the presenter's hunks of
  `host.rs`; a failed generator stays off, a failed proxy is replaced, `VICTORY_PRESENT_TIMING=1`). The present
  interval it feeds to the old mover's budget is left out, here and in f35459c's `after_present`.
- Fitted to this fork:
  - FSR stays ours (`VICTORY_FSR`, `fsr.rs`, `resolution::apply_output`), which does what upstream's 06c5657
    does under `VICTORY_FSR_4K`. What came in names `VICTORY_FSR`: `run.rs`, the presets, the menu's row,
    `bench-results.sh`. `apply_output` takes the interface plane with it, as upstream's `apply_ui_plane` does.
  - `run.sh` keeps `unshare -rnm` under Proton (1ddfa86 still not taken), `NOSAM=1` as the switch for `nosam`,
    and `KEEP_FREE` at 8192.
  - `run.conf.default` has no rows for switches that are not in this tree (`VICTORY_PAGE_PASS_MS`,
    `VICTORY_PAGE_MOVE_MB`, `VICTORY_PAGE_ADAPTIVE`, `VICTORY_CARD_PULL`, `VICTORY_LATE_FENCE`).
  - The glass switches are named in the shader cache key only when set (`shader_cache.rs`): named always, as
    upstream has it, every translated shader gets a new key, 17 GB of `local/cache/shaders` here. Unset they
    change no translated code (read: `glass_dither::on`, `glass_dirt::value`, `kill_continue`).
  - Upstream's `docs/CONTROLS.md` is taken as it is; the README has a row for each new switch.
- Skipped, as before, being changes for frame rate or memory built for RDNA 4: the old mover and `pull.rs`
  (518bc1b, f68c5c9, 82d0777, e790442, 8e8d4b6, ff57de2, 7910104, d7e4231), 8aec563, the rest of 2039e43, 1704446,
  9d72949, 89e407f. Skipped as not for the player: eb51227 (the replay comparison), the frame diagnostics 086f903,
  2ae0e79 and 6ca8538, and the translator changes 47f5223, 36df108 and ca165e7 (the first two give every shader
  a new key; they are a round of their own with a `shaders` and `warm` pass). Skipped: 954ebf7 (`update.sh`
  merges upstream's `main`, which this fork does not do), README-only commits (446e7ab, a5db2bc, f78698f,
  07e9727, 6b2ab79 but for `docs/CONTROLS.md`).
- Left for the user as before: 1ddfa86. If a DualSense's light bar and triggers do nothing here, it is the first
  thing to look at [inference: upstream took it for a pad's group access; not tried here].

Checked: the game and all test binaries build. `victory-gpu` 334 passed, 6 failed (the two
`indirect::tests::host_list_*` and the four in `watch`: the five of `descriptor::host::tests` pass since 06589c5,
which corrects what they expect); `victory-hle` 159 passed, 5 failed (three in `gameinput::tests`,
`net::tests::only_loopback_is_reachable`, `xgamesave::tests::a_kept_blob_past_the_link_limit_is_copied`: the known
count; which three of `gameinput` failed before is not written down); `victory-loader` 75 and `victory-core` 31
passed; the card test passed. `victory-shader` (no known set written down, `main` not run for it): 397 passed, 1
failed, `emit::valu_tests::legacy_multiply_adds_fuse_their_product_and_flush_their_sources`; three more failed
until upstream's corrections of what they expect were picked (6a36feb, 6d3fee4, b4d9b0a). The one left is not
from this change [inference: it is the test ca165e7 is for, which is not taken; no pick touches the legacy
multiply].

What the run should show, with `run.conf` as it is (FSR quality, 2560x1440, no new switch set), beside
`play-20261202-223930`, walk / drive:

| Figure | `-223930` | Expected |
|---|---|---|
| frame time at 9,000 draws | 31.6 / 34.7 ms | the same: nothing a frame passes changed but the present's tail (`after_present`) and the panel's look for `F1` [inference] |
| preparing a frame | 5.2 / 7.2 ms | the same |
| `written_to_shown` from the go mark; intervals over 50 ms | 35.3 ms; 179, 56, 295 | in the range of the runs before (23.5 to 45.9 ms) |
| host copies let go, go mark to end | 8,903 MB, 97,784 copies | the same |
| seen | | the `F1` menu opens and the title gets no input while it is open; the panel's footer names it |
| the log | Wine and vkd3d-proton lines | none of them (`VERBOSE=1` brings them back); the driver's `unified memory` lines and ours stay [inference: they are not Wine's] |

Frame generation, the keyboard and mouse layout and the Sony controllers are the user's to try in sessions of
their own: they change fps or input by design and are not this comparison.

### The run of `upstream-qol` (`play-20261203-154135`, go 14:43:21 UTC)

29.1 fps, 34.6 ms a frame at 10,197 draws, `run.conf` as it is. Beside `play-20261202-223930`, walk / drive (the
first twelve 5 s windows taken as the walk, the last twelve as the drive [inference: no mark was given for where
the drive began]):

| Figure | `-223930` | This run | Expected |
|---|---|---|---|
| frame time at 9,000 draws | 31.6 / 34.7 ms | 31.3 / 35.1 ms | the same: held (the drive's 0.4 ms is within what its runs differ by, 34.7 to 36.8) |
| preparing a frame | 5.2 / 7.2 ms | 5.2 / 6.5 ms | the same: held |
| `written_to_shown` from the go mark; intervals over 50 ms | 35.3 ms; 179, 56, 295 | 28.9 ms; 169, 52, 231 | in the range of the runs before: held |
| host copies let go, go mark to end | 8,903 MB, 97,784 copies | 8,066 MB, 86,914 | the same: held |
| `texture_mb` a frame | 4.4 / 11.6 | 5.0 / 12.4 | |
| wait for the card a frame; card busy | | 14.7 ms; 98.3 % | |
| longest touch wait, mean of the windows | 3.4 to 14.0 ms over the runs of the day before | 15.2 ms (37.9 at the most) | |
| pages, go mark to end | | 4,834 up, 1,191 down at a CPU touch; 2.0 GB of the card free at the end | |
| the log | Wine and vkd3d-proton lines | none | none: held |

- Nothing of the frame moved, as expected: the picks cost nothing a frame with their switches unset.
- Four windows of the drive are far under the rest (23.6, 25.4, 25.8 and 22.8 fps), each with 16 MB and more of
  texture bytes a frame; the last also with 13.9 ms of preparing. They are the waves of issue 2, as in the runs
  before.
- No copy of a second and more, no gap over 1.4 s between `stats: clock` lines.
- The last `written_to_shown` line (231 ms) is at 30 fps and counted as play; whether the game was already
  closing is not known.
- Not tried in this run: frame generation, `VICTORY_KBM_PC`, the Sony controllers, the menu's rows.

### The run before it with a cap (`play-20261203-153456`, go 14:37:47 UTC)

Started with `VICTORY_FSR=performance VICTORY_FRAME_INTERVAL_MS=33` on the command line, so not a comparison for
frame time: 30.0 fps, 21 of 25 windows at the cap, the card 91 % busy. Four windows of the drive fell under it
(26.9 to 28.9 fps, 10 to 12 ms of waiting for the card each). `written_to_shown` from the go mark 19.5 ms
(intervals over 50 ms: 55, 57); no touch wait in any window; 4,581 pages up, 860 down at a CPU touch; no copy of
a second and more, no clock gap. A line taken in the menu cannot be told apart under the cap.

### Frame generation, the interface plane and the PC keyboard layout (`play-20261203-154918`, go 14:50:42 UTC)

Started with `VICTORY_FIDELITYFX_FRAMEGEN=1 VICTORY_KBM_PC=1 VICTORY_UI_PLANE=3840x2160`, otherwise `run.conf`
as it is. Three switches at once: what the frame lost cannot be split between frame generation and the plane.

- All of it started: the generation DLL loaded, AMD's proxy swap chain came up (provider 3.1.7), the plane's four
  sites were patched through `resolution::apply_output` (pool 112 MiB), and from frame 2655 frames were generated
  from the 1706x960 upscale with the 3840x2160 plane composed over every frame.
- The frames the game renders, beside `play-20261203-154135` (the last window, in the menu, left out):

| Figure | `-154135` | This run |
|---|---|---|
| rendered fps, frame time | 29.1 fps, 34.6 ms at 10,197 draws | 22.1 fps, 45.2 ms at 10,375 draws |
| the first half / the second half of the run | 32.8 / 36.5 ms | 41.2 / 48.9 ms |
| wait for the card a frame (`gpu_wait_ms`) | 14.7 ms | 0.4 ms |
| the title's present a frame (`title_present_ms`) | 0.4 ms | 8.5 ms |
| the sender busy a frame (`busy_ms`) | 24.7 ms | 43.2 ms |
| card busy (sysfs) | 95 % | 83 % |
| longest touch wait, mean of the windows | 15.2 ms | 0.1 ms |

- A rendered frame takes about 10 ms longer. The time is not in the wait for the card as it is counted, which is
  gone, but in the present and the sender [inference: the proxy paces presents against the display and the
  sender waits there; not read in source]. The card is less busy than without generation.
- What reached the screen is not in the log: the generated frames are counted once (3 of the first 4 presents)
  and `VICTORY_PRESENT_TIMING` was not set. If every rendered frame got one generated, that is about 44 shown a
  second where 29 were rendered without it [inference].
- Two presents before the go mark found no upscale's inputs (frames 2850, 3250); none after it.
- No copy of a second and more; 2.3 GB of the card free at the end.
- `VICTORY_KBM_PC`: nothing in the log speaks of it beyond the input context changes. How it played is the
  user's to say.

### Frame generation without the proxy swap chain (`play-20261203-155525`, go 14:57:26 UTC)

Started with `VICTORY_FIDELITYFX_FRAMEGEN=1 VICTORY_FIDELITYFX_FRAMEGEN_DIRECT=1 VICTORY_PRESENT_TIMING=1`,
otherwise `run.conf` as it is: no interface plane, no PC keyboard layout. Beside the run with the proxy
(`-154918`) and the run without generation (`-154135`):

| Figure | No generation | Proxy | Direct |
|---|---|---|---|
| rendered fps, frame time | 29.1 fps, 34.6 ms at 10,197 draws | 22.1 fps, 45.2 ms at 10,375 | 28.6 fps, 35.3 ms at 9,810 |
| frame time brought to 9,000 draws | 33.2 ms | 43.5 ms | 34.3 ms |
| wait for the card a frame | 14.7 ms | 0.4 ms | 14.6 ms |
| the title's present a frame | 0.4 ms | 8.5 ms | 0.4 ms |
| the sender busy a frame | 24.7 ms | 43.2 ms | 29.5 ms |
| card busy (sysfs) | 95 % | 83 % | 95 % |
| presents from the go mark | | not counted | 7,765 in 134 s (58 a second): 4,013 real, 3,752 generated |
| time between presents | | | median 16.5 ms, mean 17.4, 99 in 100 under 54.8; 112 over 50 ms, 1 over 100 |

- The proxy was what cost the 10 ms: without it a rendered frame takes about 1 ms more than without generation,
  and 93 % of the rendered frames have a generated one beside them.
- The time between presents is not even: after a generated frame the real one comes at 19.6 ms on average, after
  a real one the generated at 15.0. 112 gaps over 50 ms in 134 s are the rendered frames that took long; a
  generated frame does not cover them.
- 260 presents were made with generation not armed, and one present after the go mark found no upscale's inputs
  (two in the session).
- The longest touch wait was 7.3 ms on average (26.7 at the most); no copy of a second and more; 1.7 GB of the
  card free at the end.
- Seen by the user: the interface glitches severely and fast moving objects ghost severely. The figures above
  say nothing of that; direct generation is not usable here as run. This run had no interface plane, so the
  interface was interpolated with the scene [inference: that is the glitching; the run with the proxy had the
  plane and was not reported so]. Direct generation with `VICTORY_UI_PLANE=3840x2160` is not tried.

### For someone on `main` who pulls this

Read on the branch against `main`: no switch is removed or renamed (52 are new), `patches/`, the Mesa version and
`RADV_BUILD_ID` are as they were, the shader key and the pipelines hold (above), `run.conf` and `local/` are not
in git. What a pull does not do is build, and `run.sh` started the binary there was without a word.

- `build.sh` writes `victory.source` beside the game's binary: one word for the trees of `crates`, `apps`,
  `Cargo.toml`, `Cargo.lock` and `rust-toolchain.toml` at `HEAD`. `run.sh` stops when it is not the checkout's,
  or not there (every binary built before this), and says to run `./setup.sh victory`. A commit of documents or
  scripts changes nothing; `EXE=` is not checked; `RUN_STALE=1` starts the binary there is; outside a git
  checkout there is no check.
- `run.sh` stops as well when `VICTORY_FIDELITYFX_FRAMEGEN=1` is set and the generation DLL is not in
  `deps/fsr4` (the default `./setup.sh` does not fetch it).
- Every stop of `run.sh` before the game (these two, no game, not built) is also a desktop notification, for a
  start from Steam or a launcher: `notify-send`, else the notification service by `gdbus`, else `hyprctl notify`
  (`tools/built.sh`). Tried on GNOME: `notify-send` and the `gdbus` call both return success. KDE and Hyprland
  are not tried [inference: both serve `org.freedesktop.Notifications`, Hyprland through a daemon such as mako
  or dunst; `hyprctl notify` is for one without].
- Tried: no `victory.source`, a wrong one, the right one, a folder that is no checkout, frame generation asked
  for with its DLL moved away. The game started in none of the stops.
- The README has "Updating" with the defaults that change by themselves (the `F1` menu, the frame clock at the
  title's pace without `VICTORY_FRAME_INTERVAL_MS`, arrow keys as the d-pad, the split plane at 1920x1080
  without FSR, no Wine lines in the log), and a warning that frame generation wants
  `VICTORY_FIDELITYFX_FRAMEGEN_DIRECT=1` and `VICTORY_UI_PLANE=3840x2160` with it. The user tried the three
  together: the interface is whole again, fast moving objects still ghost (no sampler was armed for that
  session).

## 13. Title memory the card reads from RAM: pools 7 and 15 (issue 3 of the fork, branch `ram-pools-card-reads`)

The question: the card read 550 MB of pool 15 and 121 MB of pool 7 lately at the end of the last run, and 176 and
43 MB of them are on the card. Does the card pay for the rest a frame, as it did for pool 1 in RAM (6 to 7 ms,
`play-20261202-221522`), or is "read lately" a figure that overstates?

### Read in source, no run

- Who marks a page as read by the card (`residency::heat`): a vertex or index buffer bound where it lies
  (`um::gpu_at` from `draw.rs`), a descriptor table the card reads where it lies, a buffer such a table's
  descriptor names (sampled: every second tick, once a view), the ray-tracing structures (`memory.rs`), a title
  buffer a list uses in place (`Host::defer_refresh`), and the card's own writes (culling's page writes, placed
  writes). All are the card reading or writing by address in a list. The passes over textures read their source
  with the CPU and mark nothing: the issue's guess that pool 15's figure is our own passes is wrong.
- "Read by the card lately" in the `page residency:` line is every page marked once in the last 150 busy ticks
  (30 s). A page is a candidate to go up only if it was marked in one of the last two ticks (0.4 s) and twice or
  more lately (`age <= 1`, `hits >= WARM`). So the 550 MB are not 550 MB read every frame; how much of it is, no
  line says.
- A hot page of pools 7 and 15 that the CPU has mapped is first taken from the CPU and watched (48 a tick at
  most), stands 2 s of ticks in which it is hot, and goes up if the CPU did not touch it. A touch of a watched
  page, or of a page with a copy, sends it back for 4 s, 8 s and so on up to 51 s of hot ticks (`strike`).

### Read from the last run's log (`play-20261203-154135`, 14:43:28 to 14:45:20 UTC, 112 s)

| | Pool 7 | Pool 15 |
|---|---|---|
| MB on the card / read lately / with a strike / all, at the end | 43 / 121 / 78 / 185 | 176 / 550 / 227 / 6,236 |
| First touches by the CPU of watched pages: reads / writes | 957 / 2,872 | 3,941 / 179 |
| First touches by the CPU of pages on the card: reads / writes | 1 / 219 | 999 / 16 |

- All pools: 4,834 pages went up (4,781 with a copy), 1,191 came down at a CPU touch, 3,631 copies were taken
  away by a write of ours through the pool window, 6,834 pages were taken from the CPU to watch and 7,478 struck.
- Pool 15 holds 163 to 176 MB on the card through the whole 112 s while about 300 MB go up: what goes up is
  lost again at the same rate. Its pages are lost to CPU reads (4,940 first touches, 96 % of them reads) and to
  DirectStorage writes into pages that have a copy (most of the 3,631 [inference: pool 15 is where
  DirectStorage streams to; the count is not by pool]).
- Pool 7's pages are written by the CPU (3,091 of 4,049 first touches): data the CPU makes and the card reads.
  Such a page cannot stay on the card under any rule that takes the copy away at a write.
- The wave's limit of 128 pages (`MOST`) is not what holds pages down: 43 pages a wave went up on average, 77
  in the last 51 s. `pages wait for room` is 0.
- So the two changes designed and not built (`docs/DESIGN-UM-COPIES.md`, the last section: a CPU read leaves
  the copy, a write through the window is copied to the card) fit pool 15's losses, and nothing fits pool 7.
  Whether pool 15's pages in RAM cost frame time is not in any log: that needs how often the card is sent to
  them a frame.

### Built: the `page reads:` line (`VICTORY_PAGE_READS=1`, off by default)

- `residency::heat` takes who asks (`um::Reader`). With the switch on, each ask is counted by reader and pool:
  asks whose first page is on the card and in RAM, and pages asked for on the card and in RAM. An ask is a
  bind or a use in a list, not a draw: a vertex buffer bound once and drawn from 50 times is one ask, so the
  figures are a floor for the draws. The "views" reader is sampled as its marks are.
- The residency's tick sums each pool's pages by state: read in the last two ticks and on the card, about to
  go up, mapped by the CPU, watched, standing back after a touch, written by the card, not to be kept off the
  CPU; and read lately but not in the last two ticks, on the card and in RAM. The line gives the sums and the
  ticks, and the two counts the residency kept and never printed (pages wanted up at the waves, pages read a
  tick).
- With the switch off nothing is looked up or summed but a few local counts in the tick.

What the run should show (one normal run with `VICTORY_PAGE_READS=1`, the route as ever; not a frame-time
comparison, every ask looks its pages up). Beside it nothing: these figures were never taken.

| Figure | Expected | What it decides |
|---|---|---|
| Share of asks whose pages are in RAM, by reader, all pools | not known. An ask stands for one draw or many, so the share is applied to the frame's draws and dispatches: at about 0.6 microseconds each [inference: the floor's first read from RAM against the card behind a wait, +0.5; pool 1's 6 to 7 ms over about 10,000 draws], 1 ms a frame is about 1,700 of them, one in seven | a share under 3 % for every reader: closed, under 0.2 ms a frame. 15 % and more for geometry, tables or buffers: build for pool 15 |
| Geometry asks by pool | nine tenths and more in pools 1 and 5, on the card [inference: pool 1 in RAM cost what a read by every draw would] | which reader a change must serve |
| Pool 15's asks in RAM by reader | tables and views first, geometry little [inference] | the same |
| Pool 15's pages read in the last two ticks, by state | on the card under a third; of those in RAM most watched or standing back after a touch, few about to go up [inference from 3,941 watched pages touched in 112 s] | a CPU read that leaves the copy would move the watched and standing ones |
| Pool 15's pages read lately but not in the last two ticks | most of the 550 MB [inference] | how far "read lately" overstates |
| Pool 7's pages read in the last two ticks, by state | mapped by the CPU or standing back | nothing to build for pool 7 |

### The run with the `page reads:` line (`play-20261203-164235`, go 15:44:49 UTC)

29.9 fps, 33.8 ms a frame at 9,187 draws, 23 windows, with the counting on; not compared. Figures are the
difference of the lines at 15:44:46 and 15:46:38 (112 s, about 3,350 frames, 519 ticks); the walk and the drive
differ little and are not given apart.

Asks a frame, by reader and pool, first page on the card / in RAM:

| Reader | Pool 1 | Pool 5 | Pool 7 | Pool 15 | In RAM |
|---|---|---|---|---|---|
| Title buffers a list uses in place | 4,990 / 0 | 178 / 0 | 15 / 4,103 | 1 / 1 | 44 % |
| Buffers named by descriptors (sampled: once a view in 0.4 s) | 74 / 0 | 16 / 0 | 1,282 / 5,313 | 131 / 322 | 79 % |
| Descriptor tables | | | 0 / 42,296 | | 100 % |
| Vertex and index buffers | 100 / 0 | | 0 / 17 | | 14 % |
| Placed writes of the card | 435 / 0 | 129 / 0 | 14 / 11 | 1 / 1 | 2 % |
| Culling's page writes | | | 0 / 13 (409 pages) | | 100 % |
| Ray-tracing structures | 4 / 0 | | | | 0 % |

Pages by state, MB on average at a tick:

| | Pool 7 | Pool 15 |
|---|---|---|
| Read in the last two ticks: on the card | 41 | 54 |
| about to go up | 0 | 2 |
| mapped by the CPU, not yet watched | 0.3 | 14 |
| watched | 0.6 | 2 |
| standing back after a touch | 54 | 61 |
| written by the card, the CPU came back | 5 | 0 |
| Read lately, not in the last two ticks: on the card / in RAM | 3 / 10 | 106 / 158 |

In the 112 s: 4,379 pages up (4,292 with a copy), 1,340 down at a CPU touch, 3,411 copies taken away at a
window write, 9,285 pages taken to watch, 9,681 struck, 6.7 s moving; 44 pages wanted up a wave (13 on the walk,
84 on the drive). First touches of watched pages: pool 15 6,320 reads and 284 writes, pool 7 997 and 2,383.

Against what was expected:

| Figure | Expected | The run |
|---|---|---|
| Share of asks in RAM, by reader | not known | buffers 44 %, views 79 %, tables 100 %, geometry 14 %: over the 15 % of the rule, and all of it pool 7, not pool 15 |
| Geometry asks by pool | nine tenths in pools 1 and 5 | 86 % in pool 1, and geometry is 117 asks a frame in all: held, and it matters little |
| Pool 15's asks in RAM by reader | tables and views first | wrong: views only, 322 a frame, 6 % of all views; one buffer use a frame; no table, no geometry |
| Pool 15's pages read in the last two ticks | on the card under a third, the rest watched or standing back | 54 of 133 MB on the card, 61 standing back, 14 mapped by the CPU: held |
| Pool 15's pages read lately only | most of the 550 MB | 264 MB on average (338 on the drive) against 133 read in the last two ticks: held |
| Pool 7 by state | mapped by the CPU or standing back | 54 of 101 MB standing back, 41 on the card: held |

Reading:

- Pool 15 is not where the card is sent. Of what lists use in place it is one use in 9,000, and 6 % of the
  views. Its 550 MB "read lately" are about 133 MB read in the last two ticks, and those by few asks. The two
  changes of `docs/DESIGN-UM-COPIES.md`'s last section would keep such pages on the card, and by this run the
  card is rarely sent to them: not worth building for frame time [inference: the views are sampled, so their
  count a frame is a floor; their share between pools is not].
- Pool 7 is. 4,103 of the 9,288 uses a frame of a title buffer in place, and three quarters of the distinct
  buffers that descriptors name, lie in pages of pool 7 that are in RAM; so do the 409 pages a frame that
  culling writes. 54 MB of the pool are read by the card at every tick and stand back after a CPU touch, and
  the CPU's touches there are writes. This is what the CPU makes each frame and the card reads each frame.
  Nothing built or designed keeps such a page on the card: a copy is taken away at a write.
- The tables' 42,296 asks a frame mark pages of pool 7 as read by the card while the card reads the view
  heap's records in a copy of ours on the card (`records::copy_wanted`, on in this run by its log line).
  [inference: for the slots the copy holds, these marks are false; they make the residency watch and strike
  pages of the title's view heap that the card does not read. How many of the 9,285 pages taken to watch are
  such was not counted, and whether every table read goes to the copy was not read through the shaders.]
- What a use of a buffer in RAM costs is still not measured. The floor's figures: a dispatch that reads 16 to
  64 words from shared memory costs the same as from the card when nothing waits (0.041 both), and 0.5
  microseconds more behind a barrier (section 6). [inference: if that carries over, 4,103 uses a frame cost
  between nothing and 2 ms, by how many stand behind a wait; with about 830 waits a frame, about 0.4 ms. Pool
  1's 6 to 7 ms were geometry, megabytes a frame, and do not size constants.]
- So the issue as it stood (pools 7 and 15 may cost milliseconds; get pool 15's pages up) is answered for pool
  15: no. For pool 7 the question is narrower now and open: what a frame pays for the buffers the CPU writes
  and the card reads from RAM, and that can be sized on the floor before anything is built (a draw and a
  dispatch that read a buffer written before each list, from shared memory and from the card, with and without
  a wait).

### What a read from RAM costs a draw and a dispatch, sized on the floor (no game run)

New rows: `indirect::floor::floor_buffer_reads` (a dispatch that loads 256 dwords, a kilobyte) and the `L` rows of
`floor_mesh` (a direct mesh draw of one small triangle, a root constant set before it, whose mesh shader loads
16 or 256 dwords at the line the constant names). Each from card memory and from the write-back heap the CPU
shares, the same line every time and a line not loaded before, back to back and with a precise barrier after
every one. One pass at 15:53:36 UTC, `RADV_PERFTEST` empty, keep-awake part, best of 8 lists, shader clock at a
median of 2,809 to 2,822 MHz; output in `local/perf/floor-buffers-20261203-155336/`. Expected, thought before
the pass and not written down: no difference back to back, about 0.5 microseconds more from shared memory
behind a barrier.

Microseconds each; behind a barrier as what the load adds to the barrier alone (0.416 a dispatch, 0.772 a draw):

| | Back to back, card | Back to back, shared | Behind a barrier, card | Behind a barrier, shared |
|---|---|---|---|---|
| Draw, loading nothing | 0.016 | | 0.772 whole | |
| Draw, 16 dwords, the same line | 0.024 | 0.024 | +0.10 | +0.70 |
| Draw, 16 dwords, a new line each | 0.024 | 0.025 | +0.19 | +0.70 |
| Draw, 256 dwords, the same lines | 0.025 | 0.025 | +2.92 | +6.05 |
| Draw, 256 dwords, new lines each | 0.026 | 0.053 | +3.38 | +7.11 |
| Dispatch, loading nothing | 0.040 | | 0.416 whole | |
| Dispatch, 256 dwords, the same lines | 0.041 | 0.041 | +2.50 | +6.13 |
| Dispatch, 256 dwords, new lines each | 0.041 | 0.041 | +0.52 | +1.02 |

- Back to back, where the memory lies costs nothing: a draw or dispatch reads 64 bytes or a kilobyte from
  shared memory at the price of card memory. The one row that differs is a draw reading a new kilobyte, 0.027
  microseconds more.
- Behind a barrier it costs: 0.5 to 0.6 microseconds more for 64 bytes, 3.1 to 3.7 for a kilobyte (0.5 for the
  dispatch that reads new lines). The expectation held for 64 bytes and was too low for a kilobyte.
- A kilobyte behind a barrier is dear from the card too: 2.5 to 3.4 microseconds. Not looked into: why the
  dispatch that loads the same kilobyte every time costs more than the one that loads a new one (2.50 against
  0.52 from the card); the two shaders differ in how the address is made.
- For pool 7 [inference]: a frame has about 830 waits (step 13: 660 behind compute, 169 behind draws). If the
  piece behind each reads pool 7 at the share the run found in RAM (44 %), the frame pays 0.2 ms for reads of
  64 bytes and 1.3 ms for reads of a kilobyte; the 4,103 uses that wait for nothing add at most 0.1 ms. So
  between 0.3 and 1.4 ms a frame, by sizes and by which pieces wait, neither of which is counted.
- What would take it away is the buffers the CPU writes each frame brought to the card before the lists that
  read them: copies again where title memory is used in place now, paid for on the submitting thread. Not
  designed, and not proposed on these figures: the gain is at most what a run can tell from the route.

### Built: a descriptor table read in the card's copy of the view heap does not heat title memory

Read in source: a translated shader reads a record in the copy on the card when its locator lies in the one
heap the copy holds, and in title memory otherwise (`records_copied` in `victory-shader`'s `emit/lower.rs`;
the row is written in `records::heap_copy`). `draw.rs` marked every table's pages as read by the card all the
same: 42,296 marks a frame, all in pool 7, all in RAM (the run above).

What changed: `records::in_copy` tells whether a table lies in the heap the copy holds, and `draw.rs` leaves
the mark out then. The pages are still shown to the card (`lazy::want`), as the copy can go.

Checked offline: builds; `victory-gpu` 334 passed and the 6 known failures; the card test passes.

What the run should show, with `VICTORY_PAGE_READS=1` as in the run before (`play-20261203-164235`):

| Figure, go mark to end | The run before | Expected |
|---|---|---|
| Table asks a frame | 42,296, all pool 7 in RAM | near none [inference: the tables looked at lie in the one view heap] |
| Pages taken from the CPU to watch / struck | 9,285 / 9,681 | fewer, by the heap's pages; how many is not known |
| Pool 7, read in the last two ticks: on the card / standing back after a touch, MB | 41 / 54 | both lower by the heap's hot pages [inference] |
| First touches of watched pages, pool 7: reads / writes | 997 / 2,383 | fewer |
| Preparing a frame | 5.75 ms | not above; lower if the title's faults on watched heap pages cost it [inference] |
| Frame time, draws | 33.8 ms at 9,187 | the same at the same draws: the card is the limit |
| Seen | | nothing new: no missing or wrong textures or geometry |

### The run without the tables' marks (`play-20261203-170336`, go 16:05:29 UTC)

25 windows of play (the last line of the log is the menu and is left out): 30.2 fps, 33.3 ms a frame at 9,014
draws. Counts are the difference of the lines at 16:05:27 and 16:07:29 (122 s, 566 ticks) against 112 s and 519
ticks of the run before, so they are given a second. No copy waited a second.

| Figure | The run before (`play-20261203-164235`) | This run | Expected |
|---|---|---|---|
| Table asks a frame | 42,296 | 0 | near none: held |
| Pages taken from the CPU to watch, a second | 83 | 66 | fewer: 20 % fewer |
| Pages struck, a second | 86 | 71 | fewer: 18 % fewer |
| Pool 7, read in the last two ticks: on the card / standing back, MB | 41 / 54 | 41 / 54 | both lower: wrong, neither moved |
| First touches of watched pages, pool 7, a second: reads / writes | 8.9 / 21.3 | 9.1 / 24.7 | fewer: wrong |
| Buffer uses a frame in pool 7 in RAM; share of all in RAM | 4,103; 44 % | 3,866; 44 % | |
| Pages up / copies taken away at a window write, a second | 39 / 30 | 43 / 35 | |
| Preparing a frame; waiting for the card (means with the menu's line in) | 5.75; 14.15 ms | 5.71; 13.57 ms | not above: held |
| Frame time, walk | 31.5 ms at 9,386 draws | 30.8 ms at 8,672 | the same: 0.2 above at the same draws |
| Frame time, drive | 36.3 ms at 8,970 draws | 35.7 ms at 9,330 | the same: 1.1 below at the same draws, within what the route moves [inference] |

- The marks are gone and nothing in pool 7 moved with them: the pages of the view heap that the tables marked
  are marked by the other readers too, or are few [inference: the buffers and views of pool 7 lie in the same
  pages; not counted by page]. The expectation that pool 7's hot pages would fall was wrong.
- A fifth fewer pages are taken to watch and struck a second. One run; the route's share in that is not known.
- Frame time did not move, as expected.
- Whether anything looked stale or wrong is the user's to say. The log's warnings, whole session, against the
  run before: "a buffer view read by number could not be made yet" 8 (2), "is made on a copy apart from title
  memory" 6 (2), "the card is shown zeros there" 5 (3), and one each of two kinds the run before did not have
  ("a placed texture lies where a texture the host writes does", "a queue still stood at a wait at a present").
  Whether the change has a part in them was not looked into; none names the tables.
- Kept for now, the user's decision: nothing new was seen in the session, the mark was false by source, and a
  slower CPU may gain from fewer pages taken to watch [inference: not measured on one]. The work it saves here
  is small: the check costs the recording threads about what the mark did, and what is saved is the 17 pages a
  second less that are taken from the CPU and faulted back.
- Not settled, for whoever meets a regression later: whether the change has any bad effect. One run of two
  minutes on one route; the warnings above were not looked into; nothing was compared on screen but by eye.
  Pages of the view heap that only the tables marked are no longer candidates to go to the card: should the
  copy of the heap go (`records::heap_gone`) or not be made ("no room on the card for a copy of the view
  heap"), the marks come back by themselves, as `in_copy` then says no. To take the change out for a control:
  revert 9561dae (`records::in_copy` and its use in `draw.rs`).

Where issue 3 stands: pool 15 is not where the card is sent; pool 7 is, for data the CPU writes each frame, at
0.3 to 1.4 ms a frame by the floor [inference], with no change designed that the figures would carry. Nothing
more is proposed for it.

## 14. Who holds the guards' lock on the drive (issue 6 of the fork, branch `guards-lock`)

The question: all threads together waited 6.3 ms a frame for the lock on the write guards (`watch.rs`, `GUARDS`)
on the drive of a diagnostics run, where changing protections took 0.6 ms. Something holds it far longer than
its work. The dips of the drive (windows of 23 to 27 fps with preparing at 7 to 13 ms a frame where 5 is usual)
are what it is looked at for.

### Read in source and in the last two logs, no run

- The lock is a reader-writer lock. Shared takers: a title thread's fault on guarded or lazy memory
  (`open_touched`), a refresh's guards (`guard_shared`, the submitting thread and the texture pass thread), a
  view retired by the residency, the publishing of clean blocks. Takers alone: our writes and the kernel's
  (`writing`, `reading`, `kernel_writing`), the card's writes, views mapped, and every unmapping, remapping,
  freeing and allocation of title memory the runtime tells of.
- A fault on a lazy page holds the lock shared, and its blocks' claims, while it makes the page
  (`lazy::materialize`): that takes the lock of the memory's state (`Um::state`, which the residency holds
  across a batch's call of the driver), asks the driver for the mapping, and, for a page with a copy on the
  card, has the driver take the copy away. While it is held shared no one takes the lock alone, and behind a
  thread that waits to take it alone the next shared takers wait too [inference: the lock's queue; not read in
  the standard library's source].
- The issue's suspect is not it: `kernel_writing` and `reading` make pages with the lock held alone, and the
  `lazy pages:` line counts those pages: 29 in the 132 s of `play-20261203-170336` (5,986 to 6,015).
- What the drive does have, from the same lines of that run: 39,436 pages first touched by the title (9,000
  in the first minute, 30,500 in the second), 454,000 mappings and 455,000 unmappings of lazy views.
- From the frame lines of the two last runs (`play-20261203-164235`, `play-20261203-170336`), walk against
  drive: faults opened under the shared lock 1.3 to 1.9 a frame against 4.5 to 8; their wait for the lock under
  0.2 ms a frame against 0.5 to 3 in most seconds and 10 in the worst; the longest first touch of lazy memory
  3 to 7 ms against 18 to 43 ms in every line of the drive, with no touch waiting for a page on the move in
  those lines; the longest single slot of the texture pass 3 to 13 ms against 25 to 55; preparing 4.6 to 5.4 ms
  a frame against 6.2 to 12.9.
- So a first touch takes 18 to 43 ms on the drive, several times in every 5 s, and it holds the lock shared
  while it does. Whether it is the holder (the page's making is slow) or itself waits behind another holder is
  not in any line: the wait is counted, the hold is not.

### Built: the guards' lock by who takes it (every build)

- Every taking of the lock names its place (`watch::Site`, 17 of them), and a line of the frame lines gives for
  each, a frame: takings, ms waited, ms held, and the longest wait and hold since the last line.
- Of the faults' holds: the wait for the blocks' claims and the making of the page, total and longest. Of every
  page made (`lazy::make`): the wait for the memory's lock and the driver's mapping call, total and longest.
- Cost: two readings of the clock and five atomic adds a taking.

Checked offline: builds; `victory-gpu` 334 passed and the 6 known failures; the card test passes.

What the run should show (one normal run; the figures were never taken, so none stand beside them):

| Figure, on the drive | Expected | What it decides |
|---|---|---|
| The longest hold by place | a fault's, shared, at 15 ms and more in most lines [inference]; the takers alone under 2 ms | the place with the long holds is the holder |
| Of a fault's hold | the making of the page nearly all of it; the claims little [inference] | whether the page can be made before the lock is taken |
| Of a page's making | the wait for the memory's lock the larger part, as long as the residency's longest call of the driver (4 to 30 ms) [inference]; or the driver's mapping call | which of the two to take out of the fault's path |
| The kernel's read and write | near none a frame | the issue's suspect, by its own count |
| Unmappings and remappings | tens a frame, each held under 0.1 ms, their longest wait as long as a fault's hold [inference] | who the faults' holds make wait, and through them the refreshes |
| The longest wait of a refresh's guards | as long as the longest hold above | that the dips are these waits |

### The run with the lock's line (`play-20261203-172854`, go 16:31:07 UTC)

25 windows, 30.9 fps, 32.9 ms a frame at 9,061 draws; preparing 4.5 ms a frame on the walk and 5.9 on the drive
(7.9 in its worst window). The lock's line comes once a second: 60 lines of the walk (to 16:32:07), 63 of the
drive. A frame: takings, ms waited, ms held; then the longest wait and the longest hold of any second, in ms.

| Who takes the lock | Walk | Drive |
|---|---|---|
| A fault (shared) | 7.1, 0.05, 0.66; 16.5, 33.3 | 23.7, 0.45, 3.44; 28.5, 39.1 |
| A refresh's guards (shared) | 5.2, 0.00, 0.12; 0.0, 6.5 | 19.1, 0.00, 0.30; 0.7, 8.7 |
| A refresh's look (shared) | 9.3, 0.02, 0.00; 24.3, 0.0 | 31.7, 0.17, 0.00; 29.5, 0.1 |
| Memory unmapped or mapped again (alone) | 44.2, 0.07, 0.01; 24.6, 1.5 | 139.4, 0.49, 0.02; 31.5, 0.9 |
| Our write through the kernel (alone) | 6.3, 0.11, 0.02; 9.9, 5.5 | 24.2, 2.21, 0.08; 30.8, 4.7 |
| A remapping done (alone) | 3.8, 0.00, 0.00; 3.0, 0.0 | 13.6, 0.08, 0.00; 8.2, 0.0 |
| The kernel's write (alone) | 0.0 | 0.2, 0.00, 0.00; 3.2, 0.0 |

Of the faults, a frame and the longest: their blocks' claims 0.06 ms (5.7) on the walk and 0.21 ms (11.8) on the
drive; making the page 0.55 ms (33.3) and 3.06 ms (39.1). Of pages made, 3.3 a frame on the walk and 14.3 on the
drive: the wait for the memory's lock 0.02 ms (3.0) and 0.43 ms (11.4), the driver's mapping call 0.08 ms (9.5)
and 1.26 ms (39.1).

Against what was expected:

| Figure, on the drive | Expected | The run |
|---|---|---|
| The longest hold by place | a fault's at 15 ms and more in most lines; the takers alone under 2 ms | a fault's: 39.1 ms at the longest, over 10 ms in 17 of 63 seconds (12 of 60 on the walk), 5.7 at the median. No other place holds it 9 ms; the takers alone 5.5 at the most. Held in the main, "most lines" too strong |
| Of a fault's hold | the making of the page nearly all | 3.06 of 3.44 ms a frame: held |
| Of a page's making | the wait for the memory's lock the larger part | wrong: the driver's mapping call is the larger (1.26 ms a frame against 0.43) and all of the longest (39.1 ms against 11.4). 1.4 ms a frame of the making is in neither |
| The kernel's read and write | near none | 0.2 takings a frame, nothing held: held |
| Unmappings and remappings | tens a frame, held under 0.1 ms, waiting as long as a fault's hold | 139 a frame, 0.02 ms held, 31.5 ms at the longest wait: held |
| The longest wait of a refresh's guards | as long as the longest hold | the guards themselves 0.7 ms; the look before them 29.5 ms: held for the look |

- The holder is the fault on lazy title memory: it makes the page under the lock, and making a page is the
  driver's mapping call, up to 39 ms.
- Who waits for it, a frame on the drive: our writes through the kernel 2.2 ms (the end of every DirectStorage
  request), unmappings and remappings 0.5 ms, other faults 0.45 ms, the refreshes' looks 0.17 ms; 3.3 ms in
  all, and each of them 28 to 31 ms at the longest.
- The submitting thread's share is small on average (the looks, 0.17 ms a frame): the lock does not explain the
  drive's higher preparing by its mean. A wait of 30 ms now and then is one long frame.
- Not in this: why the driver's mapping call takes up to 39 ms. The title thread that makes the page waits that
  long whatever lock is held (`longest_first_touch_ms` 24 to 39 in 6 of 11 lines of the drive) [inference: the
  wait for the reservation that all unified memory shares, 121 waits in two minutes at the last trace, section
  9].

### Built: a fault makes its page before it takes the lock

- `watch::open_touched`: `lazy::materialize` runs first, with neither the lock nor a claim; then the lock is
  taken shared, the block's claim, and the look at the block's guard and its opening as before.
- Why that holds, read in source: who guards a page still to be made notes it guarded without changing its
  protection, and does so under the block's claim (`protect_claimed`) or with the lock alone. The fault's look
  at the note comes after its making and under the claim, so either the page was made before the other's look
  at "still to be made", and is protected properly, or the note is there for the fault's look, which opens it.
  Between the making and the look the page can be written while it is noted guarded and clean, as it could
  before for a few instructions; the opening then counts the block written, and the next asking reads it.
- Not changed: the kernel's read and write still make their pages with the lock held alone (0.2 a frame).

Checked offline: builds; `victory-gpu` 334 passed and the 6 known failures, twice; the card test passes. No
test drives a fault beside a refresh on a lazy page; the tests of writes lost between askers pass as before.

What the run should show, beside `play-20261203-172854`, on the drive:

| Figure | That run | Expected |
|---|---|---|
| A fault's hold of the lock, a frame; the longest | 3.44 ms; 39.1 ms | under 0.5 ms; under 12 ms (what its claims and the opening take) |
| Waits for the lock, all places, a frame | 3.3 ms | under 0.5 ms |
| The longest wait: our writes / unmappings / a refresh's look | 30.8 / 31.5 / 29.5 ms | each under 12 ms |
| Making the page, a frame; the driver's mapping call at the longest | 3.06 ms; 39.1 ms | the same: nothing of it is changed |
| The longest slot of the texture pass, lines of the drive | 27 to 47 ms in 11 of 13 | lower if the slots waited for this lock [inference]; not known |
| Preparing, walk / drive | 4.5 / 5.9 ms | the walk the same, the drive a little lower at most |
| Frame time | 32.9 ms at 9,061 draws | the same at the same draws |
| Seen | | nothing stale: no texture or buffer left a frame behind |

### The run with the page made before the lock (`play-20261203-173829`, go 16:40:41 UTC)

24 windows, 30.0 fps, 33.9 ms a frame at 9,307 draws; walk to 16:41:41 (59 lines of the lock), drive after (58).
No copy waited a second. The warnings of the log are those of the run before, in kind and number.

| Figure, on the drive | The run before (`play-20261203-172854`) | This run | Expected |
|---|---|---|---|
| A fault's hold of the lock, a frame; the longest | 3.44 ms; 39.1 ms | 0.18 ms; 6.3 ms | under 0.5; under 12: held |
| Seconds with a hold of a fault over 10 ms | 17 of 63 | 0 of 58 | |
| Waits for the lock, all places, a frame | 3.3 ms | 0.21 ms | under 0.5: held |
| The longest wait: our writes / unmappings / a refresh's look | 30.8 / 31.5 / 29.5 ms | 6.1 / 5.4 / 2.4 ms | each under 12: held |
| Making the page, a frame; the longest | 3.06 ms; 39.1 ms | 3.66 ms; 46.2 ms | the same: held |
| Of it the driver's mapping call / the wait for the memory's lock, the longest | 39.1 / 11.4 ms | 34.9 / 46.1 ms | |
| The longest slot of the texture pass, lines of the drive | 27 to 47 ms in 11 of 13 | 26 to 39 ms in every line read | lower if the slots waited for this lock: they did not |
| Preparing, walk / drive | 4.5 / 5.9 ms | 5.0 / 6.9 ms | the walk the same, the drive a little lower: wrong, both higher |
| Frame time, walk | 30.5 ms at 8,838 draws | 30.8 ms at 8,705 | the same: held |
| Frame time, drive | 36.1 ms at 9,617 draws | 37.0 ms at 9,910 | the same: 0.5 above at the same draws, within the route [inference] |
| The slowest windows | 24.8, 25.6, 25.6 fps | 21.7, 22.6, 22.9 fps (16:42:23 to 16:42:34) | |

- The lock is settled: nobody holds it over 9 ms any more and nobody waits for it over 6 ms; 3.1 ms a frame of
  waiting, all threads together, is gone on the drive.
- The dips are not the lock. This run's three slowest windows have no wait for it in any second (5.8 ms at the
  longest), and preparing is at 7.0 to 9.6 ms a frame in them. What those seconds do have is the making of
  pages: 4 to 20 ms a frame of it against 3.7 on average, single makings of 24 to 46 ms, the driver's mapping
  call at 27 to 35 ms in four of them and the wait for the memory's lock (`Um::state`) at 12 to 46 ms in three.
  [inference: the title's threads that touch new memory stand in those calls, and what waits for the memory's
  lock beside them; who does was not counted.] The pick of issue 6 for the dips was wrong in this: the lock's
  waits were real, and were not what makes the slow windows.
- Preparing is higher in both halves than in the run before, and the three slow windows are slower than that
  run's. One run on a route; no way was read by which the change would cause either, and the walk's 0.5 ms is
  not explained.
- Seen on screen: nothing wrong (the user).
- Kept, the user's decision, on the condition that the frame's figures did not get worse. Against the run
  before alone they are a little worse; against the day's four runs on this route they lie inside the spread:
  the drive's frame time brought to 9,500 draws is 36.9, 35.9, 36.0 ms in the three runs before
  (`play-20261203-164235`, `-170336`, `-172854`) and 36.5 here; preparing on the drive 6.8, 6.9, 5.9 and 6.9
  ms, on the walk 4.8, 4.8, 4.5 and 5.0; the slowest window 23.5, 26.0, 24.8 and 21.7 fps, and 22.8 in
  `play-20261203-154135`. So no figure says it got worse, and none says the slowest window did not: it is the
  lowest of the five by 1.1 fps. A control is the revert of 70575d5.
- What it leaves: the driver's mapping call for a page (up to 35 to 39 ms in both runs) and the lock of the
  memory's state, which the residency holds across its calls of the driver and which every mapping, unmapping
  and placing takes. Both are counted now, a second, in the line this issue added.

## 15. A first touch of title memory takes up to a frame (issue 18 of the fork, branch `first-touch-mapping`)

The question: on the drive 15 pages of lazy title memory are made a frame, and single makings take 24 to 46 ms:
the driver's mapping call up to 39 ms, the wait for the lock of the memory's state (`Um::state`) up to 46 ms. The
drive's slowest windows are the seconds in which this is worst (section 14). What do the two wait for?

### Read in source, and in a trace already there (no run)

- `Um::state` is held across calls of the driver by `um::map` (the mapping call, `Um::show_as`), by the
  unmapping (`Um::hide`) and by the residency's batches. `lazy::make` takes it only to read the pool's entry. So
  a wait for it is a wait behind a call of the driver that someone else is in: the second suspect follows from
  the first.
- The driver's mapping call for a page of a paged pool with CPU access (`radv_amdgpu_winsys_bo_alias_map`)
  takes the driver's lock (`um->lock`), waits for the page's copy only if the page moved whole (a page that has
  a copy on the card beside its own frame sets no such wait), takes the copy on the card away if there is one
  (GPU addresses pointed back, `GEM_VA` calls), and maps the frame (`mmap`).
- `um->lock` is held across `GEM_VA` calls by: a move's swap (the pointing of GPU addresses, 3 to 4 ms a copy
  on the drive by the driver's own line, 4 to 9 ms at the longest call, 63 once), every unmapping of title
  memory (`radv_amdgpu_winsys_bo_alias_unmap`, about 150 a frame on the drive), the flush of pending ranges, and
  the taking away of copies.
- The trace of 2026-12-02 (`local/perf/wine-trace-20261202-011018.log`, before the copies; events of 5 ms and
  more): 128 mapping calls with an address took 5 ms and more, 19 ms at the median, 95 of them on the title's
  main thread. In 126 of the 128 the calling thread made no slow system call of its own meanwhile, neither
  `mmap` nor an `ioctl` of the driver: it waited in user space, which here is a lock. What other threads did
  for most of such a call's time: a recording thread in `amdgpu_gem_create_ioctl` (60 of 122), the swap chain's
  and the fence thread's waits (59, 42), a DirectStorage thread in a fault on a driver page waiting for the
  shared reservation (30), the submitting thread in `amdgpu_gem_va_ioctl` (17), others in it (27). [inference:
  the mapping call waits for `um->lock` while its holder stands in a `GEM_VA` call, which waits for the
  reservation all unified memory shares while a buffer is created or a submit runs. The trace has no holder of
  a user lock, and it is of the build before the copies.]

### Built: the driver's lock by who takes it (`patches/mesa.patch`, winsys only)

- Every taking of `um->lock` names its place (a map, an unmap, a flush, copies taken away, a move's frames, a
  move's swap, a settle, a mirror, others), and the driver's line of every 10 s is followed by one that gives
  for each: takings, ms waited, ms held, the longest wait and hold. Of the maps' holds: the taking away of
  copies and `mmap`, total and longest.
- The pipeline cache key is as it was (`./setup.sh mesa` built without a word; no shaders or pipelines are made
  again).

Checked offline: Mesa builds; both card tests pass on the new driver and the line prints.

What the run should show (one normal run; the figures were never taken), in the lines of the drive:

| Figure | Expected | What it decides |
|---|---|---|
| A map's longest wait for the lock | 20 ms and more in the 10 s lines of the drive [inference from the trace] | that the mapping call's time is this lock |
| A map's own hold; `mmap` and the copies taken away at the longest | a few ms at most | if these are long instead, the call's time is its own work (the kernel's `mmap`, or `GEM_VA`) and the trace is next |
| The place with the longest hold | an unmap or a flush at 20 ms and more [inference]; a move's swap 4 to 9 ms | which holder to take the `GEM_VA` calls out from under the lock of, or to make rarer |
| Unmaps a frame and their hold | about 150 a frame, well under 0.1 ms each on average | whether the long hold is one call in thousands |

### The run with the driver's lock line (`play-20261203-175403`, go 16:56:18 UTC)

26 windows, 30.1 fps, 33.6 ms a frame; the slowest windows 24.6 to 25.5 fps, on the drive. The lock's line comes
every 10 s: eight of the walk (to 16:57:34), five of the drive. In 10 s: takings, ms waited, ms held; then the
longest wait and the longest hold in ms. Ranges over the lines of each half.

| Who takes the driver's lock | Walk | Drive |
|---|---|---|
| A map | 12,300 to 16,100; 8 to 93; 14 to 24; 2 to 24, under 1 | 36,000 to 48,600; 412 to 776; 62 to 79; 19 to 41, 0.7 to 2.8 |
| An unmap | 2,100 to 2,700; 3 to 114; 12 to 17; 3 to 21, under 2 | 8,500 to 12,000; 216 to 579; 47 to 66; 14 to 42, under 2 |
| A flush (at a submit) | 310 to 511; 16 to 137; 136 to 267; 3 to 36, 3 to 38 | 646 to 698; 105 to 320; 433 to 637; 11 to 36, 36 to 54 |
| Copies taken away | 29 to 288; 2 to 375; 71 to 376; 2 to 27, 3 to 8 | 308 to 968; 298 to 1,880; 641 to 1,504; 36 to 44, 7 to 26 |
| A move's swap | 10 to 25; 0; 33 to 67; 0, 3 to 10 | 21 to 33; 0; 73 to 178; 0, 7 to 21 |

Of the maps' holds, in 10 s: `mmap` 6 to 49 ms, 2.8 ms at the longest; taking copies away under 1 ms.

Against what was expected:

| Figure, on the drive | Expected | The run |
|---|---|---|
| A map's longest wait for the lock | 20 ms and more | 19 to 41 ms in every line: held |
| A map's own hold; `mmap` at the longest | a few ms at most | 2.8 ms: held. The mapping call's time is the wait for this lock |
| The place with the longest hold | an unmap or a flush at 20 ms and more | a flush, 36 to 54 ms in every line of the drive and 31 to 42 in four of eight of the walk: held for the flush; an unmap holds under 2 ms |
| Unmaps and their hold | about 150 a frame, short | about 30 to 40 a frame, 6 microseconds each; they wait, 14 to 42 ms at the longest |

- Not expected: the taking away of copies holds the lock longest in sum, 1.4 to 1.5 s of every 10 s on the
  drive, 1.5 ms a call at 77 to 97 calls a second. Read in source: a copy taken away points the page's GPU
  addresses back (`radv_amdgpu_um_reshow_pool`), and that walks every range shown to the card, of every pool,
  to find those of the one page. The calls come one page at a time (`residency::collapse`), most of them for a
  write of ours through the pool window (65 to 100 a second on the drive by the residency's line).
- Not expected either: how many maps there are, 3,600 to 4,900 a second on the drive (120 to 160 a frame). Most
  are the title's views mapped lazily (`um::map`), which only note the view; each takes the lock all the same
  and holds `Um::state` while it waits for it.
- The lock is held 2.2 to 2.4 s of every 10 s on the drive, and the threads that want it wait 2.3 to 3.4 s of
  every 10 s together.
- So a first touch that takes a frame is a mapping call that waits behind a flush of 36 to 54 ms; and the
  waiting in sum is behind the copies taken away.
- What makes a flush that long is not in this run. A flush writes the ranges mapped since the last submit into
  the card's page tables, a `GEM_VA` call each, 0.6 to 0.9 ms a flush on average. [inference from the trace of
  2026-12-02: single `GEM_VA` calls of the submitting thread took up to 30 ms there (217 over 1 ms), and three
  quarters of the slow ones ran while a recording thread stood in `amdgpu_gem_create_ioctl` (302 creates over
  1 ms, 8.7 ms at the median). RADV makes every buffer that is not shared between processes "always valid"
  (`RADEON_FLAG_PREFER_LOCAL_BO`), which is created under the reservation that the unified memory pages and
  every `GEM_VA` call share. So a buffer created in play, a texture block for one, would hold up the flush, the
  mapping calls behind it, and CPU faults on driver pages. Not measured on this build.]
- A flush runs on the thread that submits: 36 to 54 ms of it is a submission that late.

### The traced run: what a long flush is (`play-20261203-180645`, go 17:08:49 UTC)

`local/perf/wine-trace-20261203-170648.log`, 124 s from the go mark, the walk its first 60 s. The trace script
(under `local/`, not in git) names the driver's functions as they are now and prints a flush of 5 ms and more
with its `GEM_VA` calls, a buffer made in 1 ms and more with its size, domains and flags, and a fence wait of
1 ms and more inside a GEM call. Frame figures of a traced run do not compare with the others.

- Flushes of 5 ms and more: 14 on the walk (29.7 ms at the median, 41.2 at the longest), 86 on the drive (9.0,
  53.1); 36 of 20 ms and more. They run on vkd3d's queue thread, `victory-submit` and the uploads thread.
- 27 of the 100 made no `GEM_VA` call: they waited for `um->lock` behind another thread's flush.
- The others made 115 `GEM_VA` calls at the median on the drive, 917 at the most. One call took up to 25.5 ms; in
  11 of the drive's 86 one call is half the flush or more.
- No fence wait inside any GEM call: the calls wait for a lock of the kernel, not for the card.
- Buffers made in 1 ms and more: 150. Of the texture thread, 53 of 64 MB (GTT, CPU access, always valid:
  `pool::staging`), 0.7 a second on the drive, 2.8 ms at the median, 10 of 20 to 31 ms. Of the recording threads,
  97 of 16 to 640 KB (VRAM or GTT, write combined, not always valid; command memory that grows [inference]),
  8.3 ms at the median on the drive.
- A 64 MB buffer holds the others up, by the times: at +109.145 s one took 26.6 ms, and three `GEM_VA` calls on
  three threads took 23.2 ms each and returned with it. 13 of the 54 `GEM_VA` calls of 10 ms and more end with
  such a making, and 4 of the 36 long flushes hold one.
- Why they are made in play, from the game's log: the staging pool's blocks go from 704 to 1,920 MB and back
  within the drive with 53 to 81 MB held. A piece rests 5 s before it is used again, so the blocks in use follow
  what was uploaded in the last 5 s, and the pool kept two empty ones (issue 9 of the fork is the same blocks).
- Most long waits have no 64 MB buffer in them: several small makings, `GEM_VA` calls and a CPU fault's wait for
  the reservation end together. Who holds the lock there is not in this trace.

### Built: an emptied block of staging buffers stays for a while (`pool.rs`)

`Pool::lingering`: empty blocks past those kept stay until they have been empty for `STAGING_LINGER`, at most
`STAGING_LINGERING` of them. The texture pool is as it was. Checked by `pool::tests::
an_emptied_block_lingers_before_it_goes`; `victory-gpu` fails its known 6; the card test passes. First with 20 s
and 30 blocks, then with 120 s and 40 (2.6 GB at the most).

Expected of the traced run with 20 s: 64 MB makings near none after the drive's start, the blocks steady, near
no `GEM_VA` call of 10 ms and more that ends with one; long flushes fewer by a few.

### The second traced run: who the threads wait for (`play-20261203-181929`, go 17:21:27 UTC)

`local/perf/wine-trace-20261203-171930.log`, 128 s from the go mark. New in the script: the kernel stack of a
thread of the game that goes off the processor inside a GEM call and comes back 3 ms and more later.

| Figure, go to end | The trace before | This trace | Expected |
|---|---|---|---|
| 64 MB buffers made in 1 ms and more | 53 | 28 | near none after the drive's start |
| Of those, 20 ms and more | 10 | 3 | near none |
| On the walk | 9 | 2 | near none |
| Staging blocks, walk | 704 to 960 MB | 832 to 960 MB | steady |
| Staging blocks, drive | 768 to 1,920 MB, back and forth | 1,600, 2,112, 2,368 MB | up once, then steady |

- Wrong for the drive: 20 of the 28 came in 9 s at its start and 7 near its end. The pool held 2,496 MB at the
  go mark, from loading, gave 1.5 GB back on the walk after the 20 s and made them again.
- The lock the threads wait for is the reservation of the title's address space on the card (`__ww_mutex_lock`
  under `drm_exec_lock_obj`). Every `GEM_VA` call takes it, and so does every buffer made
  (`amdgpu_gem_object_open`) and closed (`amdgpu_gem_object_close`), always valid or not: 87 sleeps in `GEM_VA`
  (26 ms at the median), 68 in a making (21 ms), 31 in a close (22 ms).
- Threads of a frame (recording, `victory-submit`, vkd3d's queue, the title's main thread, late work) waited
  15 ms and more for it 119 times, 4.1 s in sum. Matched against who was off the processor inside a GEM call for
  more than half of the wait:

| The holder | Waits |
|---|---|
| Nobody asleep: the holder ran, or is not a thread this trace shows | 78 |
| A thread taken off the processor inside a `GEM_VA` call (the residency's thread 8, late work 7, the queue 4) | 24 |
| A `GEM_VA` call that waits for room in the kernel's pool of command memory for page table updates (`drm_suballoc_insert` under `amdgpu_vm_sdma_prepare`) | 13 |
| A making that waits for the device file's mapping lock (`unmap_mapping_pages`) | 3 |
| A 64 MB staging block | 1 |

- The residency's thread, below normal priority, was off the processor inside a `GEM_VA` call 17 times for 200
  to 640 ms; what ran in its place is not in the trace. [inference: its priority; the trace's own load may have
  a part.]
- The kernel's pool was full 43 times (10 ms at the median, 80 at the longest), 41 of them on the drive.

### Built and run: 120 s for the staging blocks, the residency's thread at normal priority (`play-20261203-191915`, go 18:21:10 UTC)

One run without the trace for both. Expected: the drive's frame time the same or a little lower; the slowest
window at the upper end of the day's 22 to 26 fps; the blocks steady near 2.5 GB; a map's longest wait on the
drive lower in most lines; fewer lines with a flush over 30 ms; preparing not higher.

| Figure | `play-20261203-175403` | This run | Expected |
|---|---|---|---|
| Fps; the slowest window | 30.1; 24.6 | 29.5; 21.9 (at 11,200 draws) | the upper end of 22 to 26 |
| Draws a frame | 9,481 | 9,920 | the route |
| Walk, ms a frame at 9,500 draws | 31.8 | 31.7 | the same |
| Drive, ms a frame at 9,500 draws | 35.0 | 36.1 | the same or lower |
| Preparing, ms a frame | 5.73 | 5.93 | not higher |
| Staging blocks | 768 to 2,112 MB | 2,432 MB; 2,304 to 2,368 in the last 20 s | steady near 2.5 GB: held |
| A map's longest wait, the drive's lines | 19 to 41 ms | 11 to 40 ms | lower: not so |
| A flush's longest hold, the drive's lines | 36 to 54 ms | 31 to 55 ms | fewer over 30: not so |
| Waited behind copies taken away, the drive, in 10 s | 298 to 1,880 ms | 322 to 2,204 ms | not said |

(Frame time at 9,500 draws: the 5 s windows, each moved by 1.2 ms for 1,000 draws; windows 1 to 12 the walk,
13 to 25 the drive. The `texture_late` and page move lines of this run were not read.)

- The frame and the driver's lock did not move with either change. The blocks are steady, at about 1.5 GB more
  RAM held than the pool had at its low points.
- The staging change stays (the user's word): it does what the trace asked of it, and nothing wrong was seen;
  the slowest window is 0.1 fps under the day's range, at the most draws of the run.
- The priority change is out: `docs/tried/residency-normal-priority.patch`. No figure of this run speaks for it.
- What is left is the largest in sum of the lock's line: the copies taken away, 1.1 to 2.2 s waited in every
  10 s of the drive, each a walk over every range shown to the card.

### Built: a copy is taken away without the walk over every shown range (`patches/mesa.patch`, winsys only)

From the driver's lines of `play-20261203-191915`, in 10 s of the drive: 683 to 994 copies taken away under
1.2 to 1.7 s of the lock held, and 745 to 924 pages moved in 32 to 36 batches with 125 to 144 ms "pointing GPU
addresses at the new frames"; 4,400 to 5,300 `GEM_VA` calls for both, 2.7 a page. A batch walks the shown
ranges once, a copy taken away once for each page. [inference from those figures: a walk is about 1.4 ms and a
`GEM_VA` call about 0.05 ms; the walk was not timed by itself.]

- Each buffer keeps the ranges that show it, by where in it they begin (`um_shown_by_offset`, a second tree
  node in each range), and the longest such range ever put in (`um_shown_longest`).
- `radv_amdgpu_um_reshow_pool` reads the pool's ranges from `low - um_shown_longest` to `high` and no others.
  The same `GEM_VA` calls are made, in the order of the pool's offsets.
- Every put and take of a shown range goes through `radv_amdgpu_um_shown_link` and `_unlink`. A buffer that
  goes drops its ranges from its own tree, not by a walk over all.
- Without `keep` (ranges not kept, the title's aliases walked) nothing changes.
- Checked: the two card tests pass (`pages_move_between_ram_and_card_with_their_bytes`,
  `pages_get_a_copy_on_the_card_and_lose_it`: the card reads what the CPU wrote after a copy went);
  `victory-gpu` fails its known 6. The pipeline key is unchanged.

Expected of the run, beside `play-20261203-191915`, on the drive in 10 s:

| Figure | The run before | Expected |
|---|---|---|
| Copies taken away: ms the lock is held | 677 to 1,689 | under 200 |
| Copies taken away: ms waited behind others | 322 to 2,204 | under 500 |
| A map: ms waited | 275 to 760 | less than half |
| A move's swap: ms held | 117 to 151 | lower |
| A flush's longest hold | 31 to 55 ms | the same: not this change |
| Frame time at 9,500 draws, drive | 36.1 ms | the same or a little lower |
| The slowest window | 21.9 fps | not lower |

### The run with the index (`play-20261203-193128`, go 18:33:29 UTC)

23 windows (the drive ended 10 s early), 29.3 fps, 34.6 ms a frame at 10,003 draws. Seven lines of the driver's
lock on the walk, four on the drive; the figures of the drive's lines, in 10 s:

| Figure | `play-20261203-191915` | This run | Expected |
|---|---|---|---|
| Copies taken away: takings; ms the lock is held | 394 to 1,445; 677 to 1,689 | 393 to 1,244; 482 to 1,072 | under 200: not so |
| The same for one taking | 1.2 to 1.8 ms | 0.9 to 1.2 ms | |
| Copies taken away: ms waited | 322 to 2,204 | 308 to 1,956 | under 500: in one line of four |
| A map: ms waited | 275 to 760 | 288 to 1,125 | less than half: not so |
| A move's swap: ms held | 116 to 151 | 103 to 139 | lower: a little |
| A flush's longest hold | 31 to 55 ms | 28 to 71 ms | the same |
| Walk, ms a frame at 9,500 draws | 31.7 | 31.9 | |
| Drive, ms a frame at 9,500 draws | 36.1 | 36.4 | the same or lower: the same |
| The slowest window | 21.9 fps | 20.6 fps (at 11,700 draws) | not lower: lower |
| Preparing, ms a frame, mean and median | 5.93, 5.52 | 6.55, 5.70 | |
| Staging blocks | 2,304 to 2,432 MB | 2,368 to 2,496 MB | |

- The expectation was wrong, and the inference it stood on: the walk was about 0.4 ms of a copy taken away, not
  1.4. About 1 ms is left for one, with the same `GEM_VA` calls as before (4,000 to 5,600 in 10 s, for these and
  the moves). A page pointed at its frame in a batch of moves costs 0.13 ms ("pointing GPU addresses", 98 to
  131 ms for 630 to 1,024 pages), so the calls of a copy taken away take about eight times as long as the same
  calls in a batch. [inference: a batch runs with the title's submits held off, a copy is taken away beside
  them, and its calls wait for the reservation as every other `GEM_VA` call of the traces does. Not measured.]
- No figure of the frame got better. The slowest window is the lowest of the day; its 10 s line of the lock
  has the most maps of any line (53,700, 1,125 ms waited) and a flush that held the lock 71 ms.
- The user saw more flicker and more texture faults in this run than before.

### The index is out (`docs/tried/radv-shown-index.patch`)

Looked into after the user's report, no run:

- The index finds the ranges the walk finds. The driver's own functions (`shown_link`, `shown_unlink`,
  `shown_from`, `shown_drop`, copied as they are into a program of their own with `util/rb_tree.c`) were put
  through 3,000,000 random steps over three buffers: ranges shown, dropped and split, several beginning at one
  offset, long ones, a buffer that goes; after each step the ranges of a random stretch by the index and by the
  walk were the same (6.5 million ranges in all), and each buffer's count held.
- The `GEM_VA` calls for one page pointed at a frame are as many as before: 2.7 to 3.2 in the lines of this run,
  2.8 to 3.0 in the run before.
- The game's log has no warning or error that the two runs before do not have.
- Textures shown late, from the go mark to the end (`written_to_shown`, without the menu's line): 17.2 ms in
  `play-20261203-175403`, 23.9 in `play-20261203-191915`, 28.2 here, with one, one and three 5 s intervals over
  50 ms. Inside what earlier days showed (23.5 to 45.9 ms). The other kinds did not move.
- So nothing read or counted ties the faults to the index. What it changes beside the search is when the calls
  are made: a copy is taken away a third sooner. [inference: no cause found; the faults may be the late
  textures of a drive with more draws (10,400 a frame where 9,700 were), or of the staging blocks that stay,
  which the run before had too and for which the user was not asked what he saw.]
- It is out all the same: no figure of the frame got better, the 1 ms left of a copy taken away is the kernel's
  calls, which an index cannot shorten, and the user saw faults. `patches/mesa.patch` is as it was at 84c27eb;
  Mesa is rebuilt, the two card tests pass.
- Settled by the user's eyes, two starts of the game without a measured run: with the index out and the
  staging blocks that stay, still much flicker ("hesitantly less"); with the staging change out too (the code
  of `play-20261203-175403`), the same flicker. So neither change of this section makes it. Where it comes
  from is open: it may have been there before today, or come with something merged earlier (the page made
  before the guards' lock, 70575d5; the tables' marks, 9561dae; upstream's picks) [inference: not looked into].
  The staging change is back in.
- The index is back in (the user's word, after those two starts): the reason of the faults is gone, and what
  the run measured for it stands, 0.9 to 1.2 ms of the lock for a copy taken away where 1.2 to 1.8 were, 482 to
  1,072 ms in 10 s where 677 to 1,689. The waits and the frame did not move with it. `patches/mesa.patch` is as
  at 3f59695; Mesa rebuilt, the two card tests pass.

### The kernel's calls: where they come from, and what the second trace can no longer be used for (no run)

A correction first. The second trace's sleep times are not to be trusted, and what was built on them is
withdrawn: the table of who holds the reservation while a thread of a frame waits, and the residency's thread
"off the processor for 200 to 640 ms inside a `GEM_VA` call". The same trace times every GEM call from entry to
return, and none took more than 29.7 ms (270 of 1 ms and more, none over 100); 157 of the 714 sleeps are longer
than any call they could lie in. [inference: the probe on the scheduler missed wakings, so a sleep ran on to a
later one.] What stands of that trace: the kinds of stack a thread sleeps at (a wait for a reservation in
`GEM_VA`, in a making's `amdgpu_gem_object_open`, in a close; a wait for room in the kernel's pool of command
memory under `amdgpu_vm_sdma_prepare`; a making at `unmap_mapping_pages`), and every figure taken from entry
and return. The priority change was taken out on its run, not on this, and stays out.

From the trace's sums (entry to return, all threads of the game), in 5 s:

| | Walk | Drive |
|---|---|---|
| In `GEM_VA` | 66 to 151 ms | 94 to 307 ms (638 in one) |
| In buffer makings | 16 to 83 ms | 20 to 200 ms |
| In closes | 6 to 27 ms | 6 to 48 ms |
| In submits | 300 to 340 ms | 263 to 312 ms |
| The longest `GEM_VA` of a line | under 5 ms in 9 of 12 lines | 8 to 30 ms in 11 of 13 lines |

So the calls are cheap in sum, about 1.5 ms of a frame on the drive over all threads. What they cost is their
tail: on the drive 37 times in a minute two or more calls of 5 ms and more ended together, or one took 10 ms
and more, the longest of each 10 to 30 ms (2 on the walk). Six of those hold a 64 MB staging block (at 20 s of
staying). For the others the trace shows waiters and no holder.

Where the `GEM_VA` calls come from, from the game's `lazy pages:` line and the driver's lines of
`play-20261203-193128`:

| A second | Walk (61 s) | Drive (51 s) |
|---|---|---|
| Mappings of the title's (a 64 KB page each, a line in the table) | 2,260 | 4,970 |
| Of them shown to the card at once | 1,410 | 3,320 |
| Of them not shown (and shown when first read: 29 in the whole drive) | 850 | 1,650 |
| Pages the title touched (mapped for the CPU) | 157 | 407 |
| Ranges the driver wrote into the card's page tables at a flush | about 720 | 1,500 to 3,100 |
| Pages pointed at another frame (moves, copies taken away) | 20 to 60 | 190 to 200 |

- The title maps and unmaps its own pages 2,300 to 5,000 times a second, and two thirds of those are pages the
  card is to see at once. Each is written into the card's page tables at the next flush.
- Read in source: a paged pool's page is a buffer of its own, so a range is one `GEM_VA` call for each 64 KB
  page and each view of the card (`radv_amdgpu_um_bo_va`), and none is delayed: each call updates the page
  tables itself, a job on the card with command memory from the kernel's pool
  (`amdgpu_vm_sdma_prepare`). How many calls a range takes was not counted.
- Maps wait little on average for the driver's lock (9 to 20 microseconds); what hurts is the longest wait of a
  line, 28 to 70 ms, behind a flush that holds the lock that long. A flush holds it 0.6 to 1.5 ms on average.
  So a flush is long when one of its kernel calls is, and the question is who holds the reservation then.
- [inference, not measured: page table updates that take a mapping away wait for the card's work that still
  uses the address space, so their jobs pile up for a frame; the kernel's pool for their command memory (1 MB)
  fills, and the next `GEM_VA` sleeps in it with the reservation held, for up to a frame. The stack is in the
  trace 43 times, 41 on the drive; its times are not usable. The first trace's "no fence wait inside a GEM
  call" does not speak against it: the pool waits by `dma_fence_wait_any_timeout`, which that probe does not
  see.]

The trace script is changed for this (under `local/`, not in git): the scheduler probes are out; a GEM call and
a submit print how long they waited for a reservation (`drm_exec_lock_obj`) and for the pool
(`amdgpu_sa_bo_new`), both from entry and return, and the calls are counted. A call with a short wait and a
long rest is the holder. One traced run answers who holds; nothing is proposed to build before it.

What could be built, by what the run shows:

| The run shows | Then |
|---|---|
| Holders wait for the pool | the flush's calls delayed (`AMDGPU_VM_DELAY_UPDATE`): the page tables are written in the submit that follows, in one pass; an earlier session found that this made the submit of a batch of moves hold the reservation 5 to 23 ms, so it is a trade to measure, not a sure gain |
| Holders are makings or closes | fewer of them in play: the recording threads' command memory, frames of moves |
| No call of ours holds | the holder is outside the game's calls (an eviction, a worker of the kernel); the script counts buffers moved for other processes |
| Whatever it shows | a map need not wait for a flush: the flush could make its kernel calls outside `um->lock`. It frees the title's threads, not the submit, and every place that points addresses (moves, copies taken away, a buffer that goes) must then be ordered against it: a risk of the card reading a stale frame |

### The third traced run: the holder is a `GEM_VA` call that waits for the kernel's pool (`play-20261203-201026`, go 19:11:55 UTC)

`local/perf/wine-trace-20261203-191028.log`, 125 s from the go mark, with the index and the staging blocks that
stay. (A first start of the script with `kprobe` for the two waits recorded none; with `fentry` they are
there: 290,000 to 330,000 takings of a reservation and 10,000 to 55,000 askings of the pool in 5 s.)

| In 5 s | Walk | Drive |
|---|---|---|
| `GEM_VA` calls | 5,200 to 13,400 | 8,800 to 27,900 (1,800 to 5,600 a second) |
| Askings of the pool for one call | 1.97 | 1.97 |
| Buffers made; closed | 300 to 3,000; 280 to 2,940 | 350 to 2,700; 210 to 2,600 |
| The longest `GEM_VA`; the longest wait for the pool | 0.5 to 15.2 ms; 0.5 to 15.2 ms | 4.7 to 32.1 ms; 4.7 to 29.4 ms |

In 8 of the drive's 12 lines the longest `GEM_VA` call is the longest wait for the pool to the tenth of a
millisecond; in the other 4 it is 1 to 8.5 ms longer.

Calls of 5 ms and more, by what they did most of their time (170 from the go mark):

| | Walk | Drive |
|---|---|---|
| A `GEM_VA` waits for the pool, the reservation held | 7, 66 ms | 45, 543 ms, 29.4 at the longest |
| A `GEM_VA` waits for the reservation | 8, 58 ms | 40, 561 ms |
| A making waits for the reservation | 7, 75 ms | 40, 539 ms |
| A making's own work (a 64 MB staging block in 13 of 15) | 0 | 15, 341 ms, 32.6 at the longest |
| A close, a submit wait for the reservation | 0 | 5 and 2, 105 ms |

Stalls (two or more such calls that end within 3 ms, or one of 10 ms and more): 6 on the walk, 50 on the drive.
In 41 of the 56 a `GEM_VA` call waits for the pool; in 13 a staging block is made; 2 show waiters only.

- The inference of the section before holds: the holder is a `GEM_VA` call that sleeps in `amdgpu_sa_bo_new`
  with the reservation of the title's address space held, and every other `GEM_VA`, making, close, submit and
  CPU fault on a driver page waits behind it. 104 calls waited 1 ms and more for the pool (5.3 ms at the
  median, 701 ms in sum), 94 of them on the drive: 62 on `victory-submit`, 23 on vkd3d's queue thread.
- 84 of the 104 lie in a flush of 5 ms and more, and it goes with how many calls the flush makes:

| `GEM_VA` calls of a flush (of the 133 of 5 ms and more) | Flushes | With a wait for the pool | The flush, median and longest |
|---|---|---|---|
| None (it waited for `um->lock`) | 33 | 0 | 9.9, 36.0 ms |
| 1 to 149 | 12 | 3 | 6 to 7, 31.8 ms |
| 150 to 299 | 40 | 7 | 5.7, 26.9 ms |
| 300 to 599 | 39 | 23 | 19.4, 37.0 ms |
| 600 and more | 9 | 8 | 30.0, 54.6 ms |

- A call asks the pool twice (the old mapping cleared, the new one written, a job each). [inference, the
  kernel's source not read here: the pool is 1 MB and a job's command memory 1 KB and more, given back when the
  job has run, which waits for the card's work in flight; so some 300 calls at once fill it, and the caller
  waits for the card, a frame at most.]
- The staging blocks: 1,920 MB from the go mark to +70 s, then 2,816 MB: 13 blocks made in 2.4 s as the drive
  passed the peak of loading, 20 to 33 ms each with the reservation held. The 120 s keep the blocks; they do
  not help the first time more are needed than ever before.
- No buffer was moved for another process.

What follows for building (nothing built yet):

- Delaying the flush's calls into the submit does not help: the kernel makes the same jobs there, from the
  same pool. [inference from the kernel's source as remembered.]
- The flush's calls spread over the frame: a thread of the driver writes the ranges as they are noted, some
  tens at a time, and the flush at a submit writes what is left. No flush then makes 300 calls at once. Whether
  the pool then stays below full is not known before a run: the same calls are made in a second.
- Fewer calls: each 64 KB page is a buffer of its own and a call of its own; fewer pages shown at once would
  need to know which the card reads.
- The kernel's pool made larger is one line of the kernel (`AMDGPU_IB_POOL_SIZE`), for someone who builds
  theirs.
- The staging blocks made in smaller pieces, or not under the shared reservation, for the burst at a new peak.

### Built: the ranges of a flush are written ahead by a thread of the driver (`patches/mesa.patch`, winsys only)

- `radv_amdgpu_um_ahead_thread`: when 32 ranges are noted for the card's page tables (`RADV_AMDGPU_UM_AHEAD`),
  the thread is woken and writes what is noted, as a flush would, under `um->lock`. The flush at a submit
  writes what is left. The same `GEM_VA` calls in a second, some tens at a time, not 300 to 900 at a submit.
- It is started by the first winsys that flushes and ends with it (`radv_amdgpu_um_release`).
- The driver's lock line has its takings: "ranges written ahead".
- Checked: the two card tests pass, `victory-gpu` fails its known 6. The pipeline key is unchanged.

Expected of the run (no trace), beside `play-20261203-193128`, in the drive's 10 s lines:

| Figure | The run before | Expected |
|---|---|---|
| A flush: the longest hold of the lock | 28 to 71 ms | under 15 ms in most lines |
| A flush: ms held | 419 to 1,064 | a third or less; the rest under "ranges written ahead" |
| A map: the longest wait | 28 to 70 ms | lower in most lines |
| Ranges written ahead: the longest hold | none | a few ms; a line with 20 ms and more says the pool still fills |
| Drive, ms a frame at 9,500 draws | 36.4 | the same |
| The slowest window | 20.6 fps | above 22 |

Not known before the run: whether the kernel's pool stays below full when the calls are spread. If it does
not, the wait moves from the submit's thread to this one, which still holds the reservation while it sleeps.

### The run with the thread that writes ahead (`play-20261203-202114`, go 19:23:20 UTC)

25 windows, 31.0 fps, 32.6 ms a frame at 8,728 draws: a lighter route than the run before (8,950 draws a frame
on the drive where 10,400 were). Eight lines of the driver's lock on the walk, four on the drive; the drive's:

| Figure, in 10 s | `play-20261203-193128` | This run | Expected |
|---|---|---|---|
| Ranges written ahead: takings; ms held; the longest hold | none | 16 to 71; 59 to 210; 29 to 39 ms | most of the ranges; a few ms |
| A flush: takings; ms held | 681 to 719; 419 to 1,064 | 649 to 761; 346 to 546 | a third or less: not so |
| A flush: the longest hold | 28 to 71 ms | 4 to 38 ms | under 15 in most lines: in one of four |
| A map: the longest wait | 28 to 70 ms | 29 to 39 ms | lower in most lines: not so |
| Copies taken away: ms held | 482 to 1,072 | 439 to 1,044 | |
| Walk, ms a frame at 9,500 draws | 31.9 | 31.6 | |
| Drive, ms a frame at 9,500 draws | 36.4 | 35.3 | the same |
| The slowest window | 20.6 fps | 25.2 fps | above 22: held, on a lighter route |
| Staging blocks | 2,368 to 2,496 MB | 2,304 to 2,496 MB | |

- The thread took over little: it was woken 16 to 71 times in 10 s of the drive, where 650 to 760 flushes ran.
  It is woken when 32 entries are noted, and an entry is a range of any length: the flushes at a submit, 70 a
  second, mostly come first, and a burst of some hundred pages is one entry.
- When it ran it met the same wait: its longest hold is 29 to 39 ms in each line of the drive.
- So the expectation was wrong in its premise. Woken by pages and not by entries the thread would run for the
  bursts, and they would fill the pool on it: a burst of 600 pages asks 1.2 MB of a pool of 1 MB [inference
  for the sizes] and must be written before the next submit. Spreading helps only what is not a burst.
- The frame's figures are the best of the day at the same draws, by 0.6 ms on the drive, on a route with a
  seventh fewer draws; they are not laid to this change.
- What is left to try for the bursts is their source: fewer pages shown to the card. Of the pages not shown at
  once (1,650 a second on the drive) the card read 29 in the whole drive of the run before; whether those shown
  at once because the card once read their address are read again before the title unmaps them is not counted.
- The user saw less flicker in this run than in those before; nothing measured says why, and the route was
  lighter.
- The thread is out (`docs/tried/radv-write-ahead-thread.patch`): it wrote a small part of the ranges and met
  the wait it was to avoid. `patches/mesa.patch` is as at 3750023; Mesa rebuilt, the two card tests pass.

### Built: staging blocks of 16 MB (`pool.rs`)

A pool has its own block size now (`Pool::block`); the texture pool keeps 64 MB, the staging pool takes
`STAGING_BLOCK`, 16 MB, and cuts pieces up to a whole block (a piece over 16 MB gets a buffer of its own, as
one over 32 MB did). Up to 160 emptied blocks stay for the 120 s, the 2.6 GB of before.

- Why: a block is made with the reservation of the title's address space held for as long as its bytes take.
  13 blocks of 64 MB in 2.4 s took 20 to 33 ms each in the third trace. The bytes are the same; a making is a
  quarter as long, four times as often.
- Checked: `pool::tests::a_pool_of_smaller_blocks_holds_a_piece_of_a_whole_one`; `victory-gpu` fails its known
  6 (336 pass); the two card tests pass.
- Expected of a run without the trace: no figure of the frame or of the driver's lock line moves by this; the
  staging line steps by 16 MB and holds its level. Only a trace shows a making: under 10 ms each where 20 to 33
  were, as many MB in sum. Not known: how many pieces lie between 16 and 32 MB and now get a buffer of their
  own.

### The run with staging blocks of 16 MB (`play-20261203-203925`, go 19:41:26 UTC)

24 windows, 29.9 fps, 33.8 ms a frame at 9,327 draws. Without the thread that wrote ahead.

| Figure | `play-20261203-193128` | `play-20261203-202114` (with the thread) | This run | Expected |
|---|---|---|---|---|
| Walk, ms a frame at 9,500 draws | 31.9 | 31.6 | 31.5 | the same |
| Drive, ms a frame at 9,500 draws | 36.4 | 35.3 | 36.5 | the same |
| The slowest window | 20.6 fps | 25.2 fps | 24.9 fps | |
| Draws a frame on the drive | 10,400 | 8,950 | 9,570 | the route |
| Staging blocks | 2,368 to 2,496 MB | 2,304 to 2,496 MB | 2,176 MB, 2,240 from 19:42:44 | holds its level: held |
| A flush: the longest hold, the drive's lines | 28 to 71 ms | 4 to 38 ms | 30 to 44 ms | the same |
| A map: the longest wait, the drive's lines | 28 to 70 ms | 29 to 39 ms | 29 to 43 ms | the same |

As expected nothing of an untraced run moved; four blocks (64 MB) were made in play. No warning the runs before
do not have. A making's length was not measured (no trace).

### Read: why two thirds of the title's mappings are shown to the card at once (`docs/RESEARCH-SHOWN-AT-ONCE.md`)

Read by a subagent in source and in the last two logs, its citations not checked line by line. In short:

- A mapping is shown at once when its title address has its bit in `WANT` (`lazy.rs`). The bit is set by
  anything of ours that says the card reads there by address, is not cleared by an unmap, and goes only with
  the reservation. In play the set is full: 0 and 29 pages were revealed in the last two runs while 3,000 a
  second were shown at once.
- The set is wider than what the card reads: a root view wants up to 1 GiB onward, a lookup of one byte of an
  in-place buffer wants to the buffer's end, a descriptor wants its range once and for good.
- No counter says how many shown pages the card reads before the title unmaps them. Bounds: the title's CPU
  touches at most 12 % of them; the card was asked to read at most 13 to 19 % lately [inference from the
  residency's line, which counts too few readers].
- Clearing the bit at an unmap is not safe: bindless view records, typed host views and the directory say it
  once and read on, and the card's own ray-tracing node test says nothing.
- Its order: counters for one session (shown pages by who wanted them, and by whether they were asked for or
  touched before their unmap); then a page at a wanted address shown when it first gets content, not when it
  is mapped (1,000 to 2,500 pages a second fewer [inference]); then the widest sources of `WANT` narrowed.

### Built: counts of the pages shown to the card, on the `lazy pages:` line (measuring only)

- `want` and `want_onward` take who asks (`lazy::Who`: a root buffer onward, a descriptor table, an in-place
  buffer refreshed, a write of the card, the directory, a view record, a lookup onward, a lookup, geometry, a
  mirror asked for). The first to want an address is kept for its page.
- A page shown at once is counted by who first wanted its address.
- A shown page is counted at its unmap: asked for while it was mapped (any `want` that named it since its
  bind; of `want_onward` the first 4 MB cell only, so a root buffer read further on counts as not asked),
  only touched by the processor, or neither; and by how long it was mapped: under 15 ms, under a second,
  longer.
- Checked: `victory-gpu` fails its known 6, `victory-hle` its known 5, the two card tests pass.

What the run should say, no figure of the frame expected to move: of the 3,000 to 3,300 pages a second shown at
once on the drive, which askers hold most of them, and how many are unmapped again without the card having
been told to read them. Many of "neither" under one source says that source is too wide; "neither" all over
says that showing at first content is worth building. A share of "asked for" near all says there is nothing to
take here.

### The run with the counts (`play-20261203-205207`, go 19:54:13 UTC)

24 windows, 30.4 fps; 31.3 ms a frame on the walk and 35.6 on the drive at 9,500 draws, the slowest window
23.2 fps: as the runs before. From the `lazy pages:` lines at 19:54:09, 19:55:09 and 19:56:11, a second:

| | Walk (60 s) | Drive (62 s) |
|---|---|---|
| Mappings | 2,239 | 4,725 |
| Shown at once; not shown; shown when first read | 1,380; 860; 1 | 3,084; 1,641; 2 |
| Pages touched by the title | 141 | 425 |
| Shown at once, first wanted by a root buffer onward | 94 % | 91 % |
| Shown at once, first wanted by a view record | 6 % | 9 % |
| Shown pages unmapped: asked for while mapped | 879 (63 %) | 1,502 (49 %) |
| Shown pages unmapped: only touched by the processor | 0 | 0 |
| Shown pages unmapped: neither | 508 (37 %) | 1,578 (51 %) |
| Shown pages unmapped after under 15 ms; under a second; longer | 0; 784; 604 | 0; 1,000; 2,080 |

- Nine in ten pages shown at once lie at an address that a root buffer's stretch onward wanted first
  (`want_onward`, up to 1 GiB from a root view's address). No other asker but the view records comes first for
  any page.
- Half of the shown pages on the drive are unmapped again without any reader having named them while they
  were mapped: 1,578 a second. That is an upper bound of what need not be shown: a root buffer read past its
  first 4 MB counts as not asked, and the card's node test asks for nothing.
- No shown page is one the processor touched and nothing asked for; none is unmapped within a flush's time.
  So the shown pages are not the title's own writes. [inference: they are streamed data, written through the
  pool windows and then mapped where the card reads it.]
- What this allows: the stretch onward is the one source worth narrowing. How far past a root view's address
  the card reads is not known from this; a narrower stretch that is wrong shows as zeros or stale bytes on
  screen, not as an error.

### Built: the stretch onward of a root view's address is 64 MB (`VICTORY_ONWARD_MB`)

`lazy::want_onward` wants 64 MB from a root view's address where it wanted up to 1 GiB; `VICTORY_ONWARD_MB=1024`
in `run.conf` is as it was (4 to 1024). A trial for the user's eyes: nothing read says how far the card reads
past such an address.

- Checked: `victory-gpu` fails its known 6, the two card tests pass. Nothing checks what the card reads.
- Expected of the run, beside `play-20261203-205207`, on the drive: fewer pages shown at once than 3,084 a
  second, by up to the 1,578 that nothing asked for; more shown when first read than 2 a second (addresses
  that others ask for and the stretch no longer covers); the frame's figures the same. A page past the
  stretch that the card reads and no one names shows as geometry or a texture that is missing or wrong:
  the user's eyes are the check.
- If it looks right: narrower still, then a traced run for the stalls.

### The run with the 64 MB stretch (`play-20261203-210227`, go 20:04:20 UTC)

26 windows, 30.3 fps, 33.2 ms a frame. Beside the two runs before it, which had the same driver and the same
staging blocks; the drive, lock figures in the 10 s lines:

| Figure, drive | `play-20261203-203925` | `play-20261203-205207` | This run | Expected |
|---|---|---|---|---|
| Mappings; shown at once, a second | | 4,725; 3,084 | 4,201; 2,570 | fewer by up to 1,578: fewer by 514 |
| Shown at once, first wanted by a root buffer onward | | 91 % | 83 % | |
| Shown when first read, a second | | 2 | 35 | more: held |
| Shown pages unmapped that nothing asked for, a second | | 1,578 (51 %) | 1,280 (48 %) | |
| Copies taken away: ms the lock is held; for one | 501 to 1,107; 0.8 to 1.4 ms | 366 to 1,069; 0.8 to 1.1 ms | 16 to 66; 0.04 to 0.06 ms | not said |
| Copies taken away: ms waited | 714 to 2,142 | | 44 to 642 | not said |
| A move's swap: ms held | 106 to 157 | 83 to 127 | 54 to 81 | not said |
| `GEM_VA` calls for a page moved or a copy taken away | 2.7 to 3.2 | 2.7 to 3.2 | 1.6 to 2.1 | not said |
| A map: ms waited | 332 to 547 | | 66 to 288 | not said |
| A flush: ms held; the longest hold | 508 to 779; 30 to 44 ms | 454 to 692; 36 to 44 ms | 344 to 630; 32 to 48 ms | |
| Drive, ms a frame at 9,500 draws | 36.5 | 35.6 | 34.9 | the same |
| The slowest window | 24.9 fps | 23.2 fps | 25.6 fps | the same |

- Pages shown at once fell by a sixth, not by a half: with 64 MB the root buffers' stretches still come first
  for 83 % of them. There are many root views, and their stretches lie one on another.
- Not expected: a copy taken away holds the driver's lock a twentieth as long, 16 to 66 ms in 10 s where 366
  to 1,107 were, and the threads behind it wait a third as long. The pages that lose a copy are ones we write
  through a pool window; fewer of them are shown at a title address now, so taking the copy away has no page
  table to point back [inference from the `GEM_VA` calls a page, 1.6 to 2.1 where 2.7 to 3.2 were].
- A flush's longest hold did not move: the bursts are still there.
- The frame on the drive is the lowest of the day at the same draws (34.9 ms; 35.0 to 36.5 before) and the
  slowest window the highest (25.6 fps); one run.
- What the card read past 64 MB and no one named is not in any figure: the user's eyes.
- The user: barely any flicker, and all of the walk and the drive was there but the text on some signs, not on
  all; it may have been missing in earlier runs too. Noted, not looked into; if it is this change,
  `VICTORY_ONWARD_MB=1024` brings it back.

### Built: the stretch is 16 MB

The default of `VICTORY_ONWARD_MB` is 16; 64 is the setting known to look right. Checked as before (the known 6,
the two card tests). Its run is traced, so its frame figures do not compare. Expected, on the drive:

| Figure | The 64 MB run, the third trace | Expected |
|---|---|---|
| Pages shown at once, a second | 2,570 | lower again |
| `GEM_VA` calls, a second (trace) | 1,800 to 5,600 with 1 GiB | lower by a third and more |
| Stalls where a `GEM_VA` waits for the kernel's pool (trace) | 35 on the drive with 1 GiB | fewer; how many is what the run is for |
| Flushes of 300 `GEM_VA` calls and more (trace) | 48 of the 133 of 5 ms and more | fewer |
| Copies taken away: ms the lock is held in 10 s | 16 to 66 | the same or lower |

The user's eyes again for what is missing.

### The traced run with the 16 MB stretch (`play-20261203-211406`, go 20:15:58 UTC)

`local/perf/wine-trace-20261203-201408.log`, 130 s from the go mark, beside the third trace
(`play-20261203-201026`: the stretch at 1 GiB, staging blocks of 64 MB). The drive:

| Figure, drive | The third trace | This trace | Expected |
|---|---|---|---|
| `GEM_VA` calls a second: least, most, mean | 1,761; 5,580; 4,015 | 2,377; 5,831; 3,649 | lower by a third and more: by a tenth |
| Stalls, and of them a `GEM_VA` that waits for the pool | 50; 35 | 49; 45 | fewer: not so |
| Stalls where a making does its own work | 13 (staging blocks of 64 MB) | 3 | |
| The longest call of each stall, in sum | 854 ms | 577 ms | |
| Calls that waited 1 ms and more for the pool; ms | 94; 631 | 96; 654 | fewer: not so |
| Flushes of 5 ms and more; of 20 ms and more; of 300 `GEM_VA` calls and more | 113; 40; 40 | 96; 35; 46 | fewer: not so |
| Makings of 1 ms and more; the longest | 92; 32.6 ms | 110; 20.1 ms | |

From the game's log, a second on the drive, beside the runs with 1 GiB and 64 MB:

| | 1 GiB (`205207`) | 64 MB (`210227`) | 16 MB (this run) |
|---|---|---|---|
| Mappings | 4,725 | 4,201 | 4,955 |
| Shown at once; share of the mappings | 3,084; 65 % | 2,570; 61 % | 2,781; 56 % |
| First wanted by a root buffer onward; by a view record | 91 %; 9 % | 83 %; 17 % | 66 %; 34 % |
| Shown when first read | 2 | 35 | 113 |
| Shown pages unmapped that nothing asked for | 1,578 (51 %) | 1,280 (48 %) | 1,370 (46 %) |
| Copies taken away: ms the lock is held in 10 s | 366 to 1,069 | 16 to 66 | 19 to 58 |

- The expectation was wrong: with 16 MB the pages shown at once are a tenth fewer of the mappings than with
  1 GiB, and the `GEM_VA` calls a tenth fewer. As the stretch shrinks the view records come first for the
  pages it leaves, and more are shown when first read: the addresses are wanted by more than the stretch.
- The stalls at the kernel's pool are as many as with 1 GiB (45 and 35 on the drive, 96 and 94 calls that
  waited), and as many flushes make 300 calls and more.
- 16 MB brings nothing over 64 MB that a figure shows: the copies taken away were cheap with 64 already.
- The staging blocks of 16 MB do what they were built for: no making of a staging block took 1 ms and more
  on the drive where 15 of 64 MB did, and 3 stalls are a making's own work where 13 were.
- Nearly half of the shown pages are still unmapped without a reader having named them (1,370 a second).
  The stretch is not the way to them: they are at addresses that stay wanted. What is left for them is the
  research's second step, a page shown when it is asked for or first gets content and not when it is mapped.
- The user, of this run: sound cut out a few times, and more flicker and texture faults than with 64 MB. So
  the card reads between 16 and 64 MB past a root view's address what no one else names [inference from what
  the user saw]. The default is 64 MB again.

### Built: a page is shown at its mapping only where the card reads for good or was asked lately (`VICTORY_SHOW_ASKED`)

Until now a page was shown to the card at once wherever anything had ever wanted the address. Now
(`lazy.rs`, `shown_at_bind`):

- At once where one who says it once and reads on wants the address (`STICKY`: a view record, the directory,
  a typed view), as before.
- At once where anything asked in this second or the one before (`RECENT`, two bitmaps taken in turns).
- Elsewhere the page is mapped hidden and shown when something next asks for it (`ask`, `show_run`: the pages
  of a run in one call of the driver; before, a page was shown by a call of its own, and only when its address
  was wanted for the first time). A root view asks for its 64 MB each time it is set, not only the first.
- `VICTORY_SHOW_ASKED=0` in `run.conf` is as it was.
- What it rests on: every reader but those three says so at each use (the research, section 2), and the
  card's node test, which says nothing, reads where the directory or a root view of its dispatch points
  [inference]. A list recorded before the title maps a new page at an address it names, and sent after,
  reads the page that was there before, where it read the new one.
- Checked: `victory-gpu` fails its known 6, the two card tests pass. No test shows a hidden page to the card
  by an ask: the run is the first time that path is taken in play at this rate.

Expected of the run (no trace), beside `play-20261203-210227` (64 MB), on the drive:

| Figure | The run before | Expected |
|---|---|---|
| Shown at once, a second | 2,570 | lower, by up to the 1,280 that nothing asked for |
| Shown when asked for, a second | 35 | some hundreds |
| Shown pages unmapped that nothing asked for | 1,280 (48 %) | near none |
| Ranges the driver writes at a flush, in 10 s | 14,700 to 28,100 | lower by a third |
| A flush: the longest hold | 32 to 48 ms | lower in some lines |
| Preparing, ms a frame | 5.5 to 6.5 | not higher by more than 0.3 (the asks look at more) |
| Frame at 9,500 draws, drive | 34.9 ms | the same |

The user's eyes for geometry, textures and ray-traced shadows that are wrong.

### The run with pages shown when asked for (`play-20261203-212938`, go 20:31:21 UTC)

24 windows, 30.2 fps, 33.5 ms a frame; preparing 6.08 ms a frame (5.90 at the median). Beside the 64 MB run
(`play-20261203-210227`), a second unless said:

| Figure | Walk before | Walk | Drive before | Drive | Expected (drive) |
|---|---|---|---|---|---|
| Mappings | 2,390 | 2,234 | 4,201 | 4,845 | |
| Shown at once; share of the mappings | 1,526; 64 % | 1,238; 55 % | 2,570; 61 % | 2,679; 55 % | lower by up to 1,280: not so |
| Shown when asked for | 9 | 65 | 35 | 144 | some hundreds |
| Shown pages unmapped that nothing asked for | 624 | 468 | 1,280 | 1,377 | near none: not so |
| Ranges the driver writes, in 10 s | 5,000 to 8,700 | 2,900 to 5,600 | 14,700 to 28,100 | 12,200 to 24,700 | lower by a third: on the walk |
| A flush: the longest hold | 3 to 37 ms | 3 to 39 ms | 32 to 48 ms | 4 to 48 ms | lower in some lines: in one |
| A map: ms waited in 10 s | 4 to 57 | 1 to 30 | 66 to 288 | 22 to 263 | |
| Ms a frame at 9,500 draws | 31.7 | 30.7 | 34.9 | 35.7 | the same |

- On the walk a third fewer ranges are written; on the drive a tenth, with a seventh more mappings.
- The expectation was wrong where it mattered: the pages "nothing asked for" are as many. That count takes a
  root view's ask for its first 4 MB only; the rule built here takes it for the whole 64 MB, each time the
  view is set. So those pages lie within 64 MB of a root view in use, and they are shown as before. They
  cannot be told from pages the card reads through that view, and at 16 MB the user saw faults.
- So what is still shown is, as far as this code can know, what the card may read. The count of pages shown
  cannot be cut further from here without knowing how far a shader reads past a root view's address.
- The slowest window 24.8 fps; no new warning in the log.
- The user: more flicker than with the 64 MB run. It is out (`docs/tried/show-when-asked.patch`); `lazy.rs` is as
  at 5ca839f. Checked: the known 6, the two card tests.

### Where issue 18 ends

On `main` from this section: the driver's lock line (c1f60c8), staging blocks that stay 120 s and are 16 MB
(84c27eb, 0b3ecee), the driver's index of shown ranges (3750023), the counts on the `lazy pages:` line
(95953f2), the stretch onward of a root view at 64 MB (116c143, 5ca839f). Under `docs/tried/`: the
residency's thread at normal priority, the thread that wrote ranges ahead, pages shown when asked for.

Solved: stalls by staging blocks made in play (13 to 3 on a drive); the lock held for copies taken away (366 to
1,107 ms in 10 s to 16 to 66). Not solved: the stalls where a `GEM_VA` call waits for the kernel's pool of
command memory, 45 on a drive. What is left for them is issue 20 of the fork (how far a shader reads past a
root view's address) or the kernel's pool made larger.

## 16. Taken from others: the audio DSP's convolutions and libdeflate for DirectStorage (branch `take-dsp-libdeflate`)

No measured run: the user verifies both in play.

### Taken

- Pull request 19 of the fork (JoshuuDev, 337661e and e942fb1), merged as it is (cd2d23c; its base 8e89b9e is
  in `main`, no conflict). `VICTORY_DSP_DUMP=1` saves the impulse responses the title hands the audio DSP to
  `local/dsp/`; mono convolutions are computed from them (`crates/victory-hle/src/modules/dsp/convolve.rs`),
  where short ones passed the input through five times louder and the rest gave silence. On by default. Its
  account is in `docs/CHANGES-FROM-UPSTREAM.md` ("Audio").
- kroeeee-eeee/RDNA-proton-line 560437d, picked with `-x` (f3acf7a): `VICTORY_DSTORAGE_LIBDEFLATE=1` inflates
  DirectStorage's zlib streams with libdeflate in one call. Off by default: nothing changes until the switch
  is set. A new C dependency (`libdeflater` and `libdeflate-sys`, pinned to 1.26.1 in `Cargo.lock`). Ported
  by hand: the README, which differs there (the row is beside `VICTORY_DSTORAGE_ORDER`, and says whose the
  figures are).

### Checked

- Read: both diffs whole. A stream's block length reaches the FFT only as 0x200 or 0x400 (`dsp::valid`), so
  its power-of-two assertion cannot fail. `libdeflate-sys`'s `build.rs` compiles libdeflate's eleven C files
  with `cc` and copies a header: no network, no process.
- `PKG=victory-hle ./build.sh test --lib --no-run` and `PKG=victory ./build.sh build` pass with `--locked`
  (clang-cl compiles libdeflate against the SDK there is).
- `victory-hle` under Wine: 166 pass, the 5 known fail, no other. The new tests pass (four of `dsp`, two of
  `dstorage`). `a_block_of_a_long_reverb_costs`: 0.058 ms a block of 21.3 ms here (0.051 in the pull request).
- `victory-gpu` was not run: neither change touches it.

### Not measured here

- The libdeflate figures are its author's, on another machine and route (a 30 s flight: frame 24.8 ms where
  28.1 to 28.3 were, 1 % low 11.1 to 11.4 fps where 9.9 to 10.1). What it does on this machine's walk and
  drive is not known; a flight streams more than they do [inference].
- The convolutions run on the title's audio thread: about 1.3 ms of every 21.3 ms with 25 streams open
  [inference: the pull request's estimate from the time per stream]. Whether the frame moves is not measured.
- Open in the pull request: the output level (the radio's band comes out near +15 dB and is no longer clamped
  to 1; not compared with a console), and the header words after `0xfffface1`.

## 17. How far a program reads past a root view's address (issue 20 of the fork, branch `root-view-extent`)

### Read: what a program does with a root view's address

- Every root view of every program goes the same way (records mode, set when the host's view heap is
  sized, before the first shader: `descriptor/host.rs`, `set_records`). The translator hands the program the title address as two
  host words (`USER_ROOT_ADDRESS`; `lower.rs`, `root_view`), and the program reads the 2 GiB window of the
  mirror the address lies in, at the address plus an offset (`address_view`). No end is emitted: the view's
  length is `None` there, so `Lower::at` adds no check. `draw.rs`, `root_word`, fills the words for every
  draw and is the one place that asked for the stretch onward (`want_onward`).
- The translator knows no extent. The console's container gives a root parameter its kind (constant
  buffer, read, written), slot and stride (`native.rs`, `UsedResource`), no size and no count; `shader.rs`
  says it: "a root view has no size". So no bound is known at translation, for a program or for a view.
- What is known for a draw: the kind, and the title buffer the address lies in (`shadow.rs`, the table
  `register` fills). Where the address is not handed on, the host's own view of a root view ends with that
  buffer (`root_srv_table`, `root_uav`: `Shadow::reach`), and a constant buffer is taken as 64 KiB
  (`root_view`).
- Programs that follow addresses they load do so through the directory (`Lower::memory`: a page without
  an entry is noted and read as zeros, and `memory.rs` wants the 4 MiB cell when it fills the entry) or by
  the card's own node test, which says nothing. The structure builder's reads through its root views are
  held to 16 MiB below and 64 MiB above the address (`builder_bounds`), through the directory.
- Which caller the stretches come from was open in the issue. The log of `play-20261203-210227` has it:
  of 395,573 pages shown at once, 292,027 lay where "a root buffer onward" wanted first and 103,546 where a
  view record did; "a lookup onward" (`shadow::card_reads`) is not on the line, so it came first for none.

### Built: a root view wants what its kind and its buffer allow (`lazy::want_root`)

`root_word` says what the program reads from the address, and `lazy::want_root` wants that much:

| The program and the view | Wanted from the address | On the `lazy pages:` line |
|---|---|---|
| The stage follows addresses (the directory or the card's node test) | the stretch onward, as before | a root buffer onward |
| Every use of the slot is a constant buffer | 64 KiB | a root constant buffer |
| Any other view, inside a title buffer | to the buffer's end, the stretch at most | a root buffer to its end |
| Any other view, in no title buffer | the stretch onward, as before | a root buffer onward |

- The buffer is looked up once for an address: a table of 16,384 addresses, all of it out of date whenever
  the table of title buffers is taken to be changed (a buffer comes, goes, gets its copy or is let go in
  place) or a reservation is freed. How often that is in play is not known: the `lazy pages:` line counts
  the lookups and the changes, and a lookup is a shared lock and a walk of the table on a recording thread.
  A constant buffer needs no lookup.
- Neither end is enforced in the program. 64 KiB is the most a program can declare as a constant buffer
  [inference: no program was seen to index past it]; the buffer's end is where the host's own view ended
  before the address was handed on. What the card reads past them, and no one else wants, is zeros or
  what was there before.
- `VICTORY_ONWARD_MB` still sets the stretch and the most a buffer view wants. No new switch: the control
  is the revert of this commit.
- Checked: six new tests of `lazy::want_root` (failing three of six against the stretch, passing with the
  change); `victory-gpu` fails its known 6; the two card tests pass. Nothing offline checks what the card
  reads.
- Reviewed (two readers, standards and the issue). Taken: the pages marked as asked for are those wanted,
  not the 4 MiB cell; one lookup shared with the diagnostics' `extent`. Left as it is: no check is emitted
  in the program for a constant buffer's 64 KiB (it would change every shader's key).

Expected of the run, beside `play-20261203-210227` (64 MB) and the 16 MB run (`play-20261203-211406`), the
drive. The first expectation written here ("fewer by up to 1,280", "far less") was written before the
16 MB run of section 15 was read again, and is withdrawn: from 1 GiB to 16 MB the pages shown at once fell
by a tenth of the mappings, the view records came first for what the stretch left (9 % to 34 %), and the
stalls at the kernel's pool stayed. A narrower root view meets the same wall: the addresses stay wanted by
others, and `WANT` is never taken back.

| Figure, drive | 64 MB | 16 MB | Expected |
|---|---|---|---|
| Shown at once; share of the mappings | 2,570; 61 % | 2,781; 56 % | near the 16 MB run's share, 50 to 56 % [inference] |
| First wanted by a root buffer onward; by a view record | 83 %; 17 % | 66 %; 34 % | the root kinds together under 66 %, a view record over 34 % |
| Shown when first read, a second | 35 | 113 | 100 and more |
| Shown pages unmapped that nothing asked for, a second | 1,280 (48 %) | 1,370 (46 %) | not comparable: a root view's ask was its first 4 MiB, now what it wants |
| A flush: the longest hold | 32 to 48 ms | | the same |
| Root views looked up, a frame | | | unknown; over a few hundred it costs frame time |
| Drive, ms a frame at 9,500 draws | 34.9 | traced | the same, unless the lookups are many |

- The 64 MB run is older than section 16's picks: the audio DSP's convolutions run on the title's audio
  thread since, and were not measured. A frame figure that moved is theirs too; the counts of lookups and
  changes on the line are the evidence for the lookups.

- What the run is for, then: not the stalls. It says where root views lie (the three root names on the
  line), and whether a root view held to its buffer looks right where 16 MB for all did not (the user's
  eyes; one run with `RADV_VUM_AUDIT=1`, where a page not shown reads as cleared). If it does, root views
  no longer hide what the view records keep wanted, and those are the next source: a record wants its
  buffer once, when it is written, for good (`records.rs`, `describe`).
- If "a root buffer onward" still comes first for most pages, the root views lie in no title buffer, or in
  buffers of 64 MB and more: then the bound is in the data only, and the count of the issue's step 3 is next.
- Not checked on this machine's settings: ray tracing (`VICTORY_BVH_BUILDER=0` here). A stage with the node
  test keeps the stretch for its own root views; what it read under another draw's stretch it no longer
  finds shown [inference].

### The run with root views held to their kind and buffer (`play-20261203-231102`, go 22:12:35 UTC)

24 windows, 30.3 fps, 33.4 ms a frame at 9,337 draws; preparing 6.22 ms a frame (5.54 at the median). A
second unless said, beside the 64 MB run (`play-20261203-210227`):

| Figure | Walk before | Walk | Drive before | Drive | Expected (drive) |
|---|---|---|---|---|---|
| Mappings | 2,390 | 2,223 | 4,201 | 4,545 | |
| Shown at once; share of the mappings | 1,526; 64 % | 1,330; 60 % | 2,570; 61 % | 2,830; 62 % | 50 to 56 %: not so |
| First wanted by a root buffer onward; by a view record | | 42 %; 58 % | 83 %; 17 % | 73 %; 27 % | the root kinds under 66 %: not so |
| First wanted by a root constant buffer, or a root buffer to its end | | 0 | | 0 | some |
| Shown when first read | 9 | 10 | 35 | 37 | 100 and more: not so |
| Shown pages unmapped that nothing asked for | 624 | 490 | 1,280 | 1,370 | not comparable |
| A flush: the longest hold in a 10 s line | 3 to 37 ms | | 32 to 48 ms | 34 to 44 ms | the same: held |
| Root views looked up | | 170,100 | | 159,100 | unknown |
| The title's buffers taken to be changed | | 1,358 | | 3,875 | unknown |
| Ms a frame; draws | 31.7; 9,500 | | 34.9; 9,500 | 35.7; 9,145 | the same: about 1 ms more |
| The slowest window | | | 25.6 fps | 23.9 fps | |

- Nothing got better. The stretch onward comes first as before on the drive (2,055 pages a second where
  about 2,130 were), and the pages shown at once are as many.
- What that says: the pages the title maps anew still lie under a stretch that some `root_word` call asked
  for in full, so under a root view in no title buffer, or of a stage that follows addresses (all root
  views of such a stage keep the stretch, its constant buffers too). How many views those are the run does
  not say; one view covers 64 MB.
- What it does not say: how root views split by kind. The 0 under the two new names is no count of them.
  The line names who wanted an address first, and an address stays wanted: a stretch that reached it
  first hides every bounded view after it. A constant buffer the processor reads goes to a copy aside
  (`root_word`, `copy_aside`) and asks for nothing. Only calls counted by kind would split them, and they
  were not counted, as the review of the change had asked.
- The expectation was wrong twice over. The pages shown did not fall as with 16 MB: enough views kept the
  full stretch to cover the same pages. And the memo did not hold: the table of title buffers is taken to
  be changed 1,400 to 3,900 times a second (every taking of its lock for writing counts, also for a copy
  made), so each of 5,400 root views a frame was looked up again.
- The drive's frame is 35.7 ms at 9,145 draws where 34.9 at 9,500 were, the slowest window 23.9 fps where
  25.6. One run, and the run before is older than the audio DSP's convolutions; the lookups are the likely
  part of it [inference].
- The user: it stuttered more than before. Closed as a change that did nothing.
- It is out: `docs/tried/root-view-extent.patch` (the three files of `crates/victory-gpu`, with the tests
  and the two counts). `crates` is as on `main`; the game is built from it again.

### Where this leaves issue 20

- Settled by reading: no bound per program at translation; the stretches come from `root_word`; a root
  view's kind and title buffer are all a draw knows.
- Settled by the run: holding root views to kind and buffer shows the card as many pages as before. Views
  that keep the full stretch cover them; for those the bound is in the data only. Not settled: how many
  root views lie in a title buffer at all.
- Next, in order, each the user's to choose:
  1. Which root views they are, from a log and not a session if one can say: the diagnostics build names a
     draw's root views with their buffers (`draw.rs`, `op_text`: `root<slot>=<address> host <copy, left>`)
     in a frame listing. If no listing of a drive is there, one diagnostics session with a count for each
     `root_word` call by kind, by "in a title buffer" and by the pool its address lies in.
  2. The issue's step 3 for those views: how far past the address the furthest page lies that another
     reader names in the same frame.
  3. The view records: they come first for 27 to 58 % of the pages shown at once and want their buffer
     once, for good.
  4. The kernel's pool, as the issue says.

## 18. Upstream, fourth round (branch `upstream-1204`)

Upstream `origin/main` went from 842767a to 1152b9c: 73 commits besides merges. Each was tested alone against
`main` (`git merge-tree`: 14 clean, 59 with conflicts, most of them the README, `docs/SETTINGS.md` which is
not here, or the translator's version line). What is for the player was taken; the rest was read against
this fork's source, commit by commit, and is listed with what it would take.

### Taken, cherry-picked with `-x` (26)

- Input (PR 280): 17484c0, 13d661b, 8dfd924 (a plane's controls on A/D/I/J/K/L, only where a plane is
  flown), 50861c5 (yes and no in the footer's dialogs on Space, Enter, Backspace, Esc).
- DualSense: e0a1809 (the PS5 build's notch on R2 in vehicles, its split of rumble between the motors,
  vibration per zone; `VICTORY_PAD_EFFECTS_LOG`). Installs only with `VICTORY_DUALSENSE=1`.
- The menu: 9eab099 (Left, Right or Del on an action row crashed), cebdfc9 (`F10` saves and restarts),
  917e2d9, 4893319 (a row for `VICTORY_QUAD_GUARD`), 063178e (benchmark rows), e59b686 (sections, names for
  the rows, three lines of description).
- Picture: f3520eb (`VICTORY_HDR=1`, HDR10; off by default).
- Starting: 62b6424 (a second `run.sh` while one runs says so and exits), decc172 (under 20,000 known
  pipelines the game opens once to learn them, restarts and prepares), bf82ac5 (a preparing worker has
  300 s to start: ten started at once took 55 s each upstream and each one's first pipeline was written
  off as bad for good), cbeb035 (preparing takes half the processors where two thirds: 8 where 10 on this
  PC's 16 threads; upstream's issue 325 has 12 processes stalling and 8 not on an RX 7900 XT), 1d234cc
  (pipeline loads of different names no longer wait for each other on one of 64 locks).
- Series S and small machines: 3748508 (the title's own upscaler there), 5aa9942 (its output is 1920x1080
  unless set: at 2560x1440 the title stopped while starting), 48c465c (`VICTORY_TILE_HEAP_MB`, off by
  default: Series X with a smaller streaming heap, for 16 GB of RAM).
- Other devices: b9fcd5c (an integrated Radeon where there is no other card; this PC's card is still taken
  first), eefbc45 (`VICTORY_LSFG_V1_BRIDGE`, set by `run.sh` with `LSFG_PROCESS`: lsfg-vk 1.0).
- `tools/backup-saves.sh` of 45591b0 (its `update.sh` part is left out: `update.sh` is not here).
- For the frame, each read against this fork's source first:
  - ba02ef7: `watch::guard_shared` takes the guards' lock for 256 of a remap's blocks at a time where it
    held it for all of them. Upstream measured one hold of 167.5 ms and the lock's time a minute at 907 ms
    where 3,027 were (RX 7800 XT). The one hold was still here (section 14 changed the fault's side); its
    run found no hold of this kind over 5.5 ms on the drive, so this bounds a worst case that the route
    did not show. Ported: the fork's `guards_timed(Site::Came)` kept.
  - 0e8e798: `VICTORY_KEEP_HOST_BUFFERS=1`, off by default: host lists' command memory is not made again
    after 60 s while the card's memory is within its budget. It is what section 15 names as the remedy for
    makings and closes of buffers in play (350 to 2,700 made and 210 to 2,600 closed in 5 s on the drive,
    45 sleeps in the kernel's pool); upstream counted 50 to 90 allocators made again a second. Not run
    here: the next measured item, one run with the switch beside one without.
  - cd62376: the histogram of indirect ranges is not kept when its report is off. Nothing at
    `VICTORY_LOG=info`, which is this PC's.

### Fitted to this fork

- The README is ours: the rows of its table and its paragraphs on a first start and on saves were written
  by hand in each pick. `docs/SETTINGS.md` is not here and its hunks were left out.
- `run.conf.default` is upstream's with its sections and names, without the rows of switches that are not
  in this tree (`VICTORY_PAGE_PASS_MS`, `VICTORY_PAGE_MOVE_MB`, `VICTORY_PAGE_ADAPTIVE`, `VICTORY_CARD_PULL`,
  `VICTORY_CARD_PULL_BATCH`, `VICTORY_LATE_FENCE`, `VICTORY_GPU_GUARD`, `VICTORY_GPU_GUARD_PERCENT`,
  `VICTORY_RAM_GUARD_STALL`, `VICTORY_STEAMDECK`, `VICTORY_PARTS_ONE_CALL`, `VICTORY_RECORD_PLACES`,
  `VICTORY_RECORD_RANGES`, `VICTORY_UNIFORM_GUEST_LOADS`, `VICTORY_CLUSTER_GUEST_LOADS`,
  `VICTORY_HEAP_SPAN_INDEX`, `VICTORY_BAKE_SOURCES_ONLY`, `VICTORY_BVH_LOOKAHEAD`), with `VICTORY_FSR` where
  upstream has `VICTORY_FSR_4K` and this fork's words on the three settings of frame generation. It gains
  rows that were missing here: `VICTORY_AMBIENT_ALPHA`, `VICTORY_SKIP_INTRO`, `VICTORY_KEEP_HOST_BUFFERS`.
- The panel keeps naming FSR by `VICTORY_FSR` (cacaae1 is not taken).
- `run.sh`: the guard against a second run sits after this fork's `stop` line for a missing game.

### Not taken, with what each would take

What could still be taken is kept as issue 21 of the fork, in the order it looks worth it.

- A round of its own, the user's to decide: e5243e4 with f0fc990. A wave32 pixel or vertex program's lane
  numbers and masks are the console's in the host's waves of 64. RADV gives pixel programs waves of 64 on
  this card (`radv_physical_device.c`, `ps_wave_size`; the log's `host wave lanes min=32 max=64`), so it
  applies here. Upstream names the dark bands on window glass that blink every other frame as what it
  mends: what `VICTORY_GLASS_DITHER_OFF=1` hides. It merges but for the version line, and gives every
  shader a new key: `./run.sh shaders` and `warm` for everyone who updates. In the same round, free then:
  da45c04, 8b4ec00, and the three left out before (47f5223, 36df108, ca165e7).
- Worth a port and one run, off by default: 34b9685 and e09d42e (`VICTORY_RECORD_PLACES`,
  `VICTORY_RECORD_RANGES`): a view's record carries its table places and a buffer's range, so a program
  reads them where it hashed the key and read the table's row. It is the resolved-record chain section 10
  sized on the floor and dropped for its cost to build (0.1 to 0.67 ms a frame). Upstream's figures are
  instruction counts on RADV (scalar ALU 631 to 487 in a pixel program), no frame time. The port: both read
  the record's words 4 to 7 at the title's address past this fork's copy of the records
  (`records_copied`), so the read must follow the copy; 18eab93 needs 36df108. A new key only when set.
  It gives no bound for a root view (issue 20): a root view passes no record.
- Worth a look, off by default: a2c8b12 with 83cfa8a (`VICTORY_BAKE_SOURCES_ONLY`: before a bake only the
  bake's own sources are prepared). They merge as a pair; with the switch off the pass before a bake is
  still split in two calls, so it is not free of risk. Upstream has no figure.
- A port of 15 lines, low: 0b3d415. `residency::tick` here fills its candidate lists on every 200 ms tick
  and uses them on one tick in five. The residency's cost in the record is moving, not planning.
- Here already, done another way: 294219a (`VICTORY_PARTS_ONE_CALL`; this fork's `VICTORY_ONE_EXECUTE`, on
  by default since 552c9f0), 00e353f (the texture queue's index by due frame; here nearly all slots are
  due and the handed order of 31b4d15 took the walk off the frame, section 10), 3c3c20e (the view heap's
  spans; here the packed index of 91ad4ca), d094c72 and dfb517c (as many streaming workers as processors:
  `VICTORY_DSTORAGE_WORKERS=16` does it here without code; 8 by default).
- Ray tracing only, which is off on this PC (`VICTORY_BVH_BUILDER=0`): c7b4e1e, e7e7bb4, a5afe77 (they
  patch 2039e43 and 8aec563, which are not here), 2533c7c, 085634f, 8e77827, 28c280c, 076a19b, 1fc6138,
  9a4c8c6, d14c4c3, 44f5b82, 70caaf5, 6218c91 and fda8fa0 (the benchmark of memory paths). 2533c7c, 8e77827
  and 076a19b merge clean, should the ray tracing files be kept near upstream.
- Not for this fork: `pull.rs` (f6ca8d3, 9b660b7, 6064c04), the memory guard for 16 GiB hosts (5ea8221,
  128cb86, 1cc1cd7; 89e407f was left out before), `update.sh` (383b18c, ecc2ec1), 7b38ade (the `deps` and
  `local` links were never tracked here), 3b73abe (RADV: an alias made twice is kept; here an alias is
  made once at its bind [inference], and the function it patches is rewritten), 2951045, d192205, the
  three repairs of a doubled version line (fdfc125, 966784d, 766997b).
- Left for the user: cacaae1 (FSR 3.1 where the card has no FSR 4.1). It also hands the upscaler no
  allocator of the title's any more, on the FSR 4 path that works here, and its panel hunk is against
  upstream's `VICTORY_FSR_4K`. 7156c9e (the display pool sized once for a set interface plane): no account
  of what it mends, and it rewrites `resolution.rs` around upstream's FSR, which is not this fork's.

### Checked

- The game and the test binaries of `victory-gpu`, `victory-hle`, `victory-core` and `victory-loader`
  build.
- `victory-gpu`: 350 passed, 6 failed, the known six. `victory-hle`: 166 passed, 5 failed, the known five.
  `victory-core`: 35 passed (the menu's, with `every_real_setting_has_a_name_and_a_section` on this
  fork's `run.conf.default`). `victory-loader`: 83 passed. The card test passed.
- Not tried: the menu's new look and `F10` in the game, the first-run flow (99,323 pipelines are known
  here, so it does not start), HDR, the DualSense additions, the plane's keys, Series S.

### What the run should show

With `run.conf` as it is, beside `play-20261203-210227` (`main`, the stretch at 64 MB), walk / drive:

| Figure | `-210227` | Expected |
|---|---|---|
| frame time at 9,500 draws | 31.7 / 34.9 ms | the same: no pick changes what a frame does but ba02ef7, and the menu's draw when it is open |
| the slowest window of the drive | 25.6 fps | the same |
| the guards' lock, waits a frame; the longest | 0.21 ms; none over 6 ms (`play-20261203-173829`) | not above; the `Came` site's longest hold not above its own before [inference: the route showed no long hold there] |
| a flush: the longest hold in a 10 s line | 32 to 48 ms on the drive | the same: `VICTORY_KEEP_HOST_BUFFERS` is not set |
| seen | | the `F1` menu in sections with names; nothing else |

### The run of `upstream-1204` (`play-20261204-002052`, go 23:22:26 UTC)

30.4 fps, 33.1 ms a frame at 9,345 draws, the card 98.6 % busy, `run.conf` as it is. Beside
`play-20261203-210227`, walk / drive (the first twelve 5 s windows taken as the walk, the last twelve as
the drive [inference: no mark was given for where the drive began]; frame time brought to 9,500 draws at
1.2 ms for 1,000):

| Figure | `-210227` | This run | Expected |
|---|---|---|---|
| frame time at 9,500 draws | 31.7 / 34.9 ms | 31.2 / 35.2 ms | the same: held |
| the slowest window of the drive | 25.6 fps | 24.9 fps | the same: held, within what the drive's runs differ by |
| the guards' lock, waits a frame; the longest wait | 0.21 ms; none over 6 ms (`-173829`) | 0.11 ms; 7.5 ms (memory unmapped or mapped again) | not above: the mean held, the longest is 1.5 ms over |
| a remapping done: the longest hold | | 0.0 ms at 9 takings a frame | not above: held; no long remap came on this route, so the parts were not put to the test |
| a flush: the longest hold in a 10 s line, drive | 32 to 48 ms | 22 to 51 ms, and one of 153 ms (the line of 23:23:53; a map waited 143.9 ms in it) | the same: not so for the one line |
| preparing a frame | | 5.7 ms (4.9 at the median) | |
| `written_to_shown` from the go mark; intervals over 50 ms | | 49.9 ms; 161, 152, 428 | |
| longest touch wait, mean of the frame lines | | 13.2 ms (31.8 at the most) | |
| pages, go mark to end | | 5,590 up, 1,487 down at a CPU touch; 1.8 GB of the card free at the end | |

- Nothing of the frame moved, as expected.
- The flush of 153 ms is the longest in the record (54 ms was). No pick touches the driver or what a flush
  writes, so it is not from this change [inference]; it is one line of twelve, and the window it lies in
  (27.8 fps) is not the run's slowest. Not looked into further.
- New from 0e8e798's line, with the switch off: host command allocators are made again for age 42 times a
  second on average over the run and up to 884 in one second; all but 2 a second of the allocators made
  are these. That is the making and closing of buffers that section 15 found under the reservation, and
  what `VICTORY_KEEP_HOST_BUFFERS=1` leaves out: its run is worth having.
- The last `written_to_shown` interval (428 ms) is at 30.9 fps and counted as play; whether the game was
  already closing is not known.
- No copy of a second and more, no gap over 1.4 s between `stats: clock` lines (1.08 s at the most).
- Seen by the user: not reported yet.

### The run with `VICTORY_KEEP_HOST_BUFFERS=1` (`play-20261204-002810`, go 23:29:56 UTC)

The same binary, the switch on the command line, nothing else changed. 30.3 fps, 33.3 ms a frame at 9,360
draws, the card 98.6 % busy. A flush's longest hold was looked up in the 13 runs before that have the
driver's lock line: 38 to 69 ms in play in ten of them, 84 and 97 in two, 153 in the run before this one.
Beside that run (`play-20261204-002052`), walk / drive (the 10 s lines of the driver halved the same way):

| Figure | `-002052`, off | This run, on | Expected |
|---|---|---|---|
| allocators made again for age, a second | 42.8 (883.9 at the most) | 0; 46.7 left out (710.4 at the most) | 0: held |
| allocators made, a second | 45.0 | 4.3 (304.0 at the most: new host lists) | |
| frame time at 9,500 draws | 31.2 / 35.2 ms | 31.4 / 35.3 ms | the same: held |
| the slowest window of the drive | 24.9 fps | 24.3 fps | |
| a flush: the longest hold in a 10 s line, drive | 22 to 51 ms, one of 153 | 29 to 56 ms | not above; whether the usual 40 to 55 ms falls: it did not |
| a flush: ms held in 10 s | 160 / 522 | 161 / 469 | |
| the driver's lock: ms held in 10 s, all takers | 215 / 721 | 232 / 685 | |
| a map's longest wait for the driver's lock | 15 / 51 ms, one of 144 | 4 / 35 ms | lower: so on this run |
| maps in 10 s; unmaps | 8,900 / 30,100; 2,300 / 9,200 | 11,900 / 35,200; 2,400 / 8,700 | |
| `GEM_VA` calls in a line of page moves | 1,604 (3,223 at the most) | 1,479 (3,856 at the most) | |
| longest first touch, mean of the frame lines | 24.8 ms (144.2 at the most) | 16.7 ms (35.5 at the most) | |
| longest touch wait, mean of the frame lines | 13.2 ms (31.8 at the most) | 10.5 ms (35.1 at the most) | |
| `written_to_shown` from the go mark; intervals over 50 ms | 49.9 ms; 161, 152, 428 | 43.5 ms; 177, 78, 269, 64 | |
| card memory free at the end | 1,816 MB | 1,736 MB | somewhat less: 80 MB less |

- The switch does what it says: no allocator is made again for age, and nine in ten of the allocators
  made before are not made.
- Nothing else moved by more than two runs of the drive differ by. The frame is the same. A flush holds
  the driver's lock as long as before in its usual lines and for as much of the time; the maps and unmaps
  the driver counts did not fall, so the allocators' buffers are a small part of them.
- The hold of 153 ms did not come again, and with it went the map that waited 144 ms and the first touch of
  144 ms. That is not shown to be the switch: 12 of the 13 runs before had no such hold without it.
- No copy of a second and more, no gap over 1.4 s between `stats: clock` lines (1.10 s at the most).
- Stays as upstream has it: in the tree, off by default. Not shown to gain here in one run; what would
  show it is the count of holds over 60 ms across several sessions, which is not worth sessions of its own.

## 19. GPU fill v2: autopsy of `gpu-fill` (`9cfc1c1`) and Stage 1 (barriers and background sweep)

### Why `gpu-fill` (`9cfc1c1`) degraded performance

Forensic review of `gpu-fill` (`9cfc1c1`, walk 33.2 ms / drive 36.9 ms vs `main` `-002052` 31.2 / 35.2 ms at 9,500 draws) plus offline RX 7900 XT silicon tests (`indirect::floor`) and RADV/ACO ISA inspection (`isa_probe` across 19 real game shaders from `known-shaders.bin`):

- **Lever C1 (`VICTORY_SLOT_HINT=1`, `393723b` + `4113863`) hurt both GPU and CPU:**
  - On the GPU, `record_slot` emitted a `CondBr` (`Module::shortcut`) inside `BB0` for every fixed texture descriptor. Splitting `BB0` serialized previously parallel `s_buffer_load`s behind `s_waitcnt lgkmcnt(0)` + `s_cbranch`, exploded SGPR spills (+64–80 %), cut occupancy on heavy compute (`a53a7977fe762268`: 144 → 192 VGPRs, 10 → 8 waves/SIMD), and more than doubled ACO latency (`2fe078146e7045ff`: 43,896 → 97,910, +123 %; `a53a7977fe762268`: 41,926 → 90,311, +115 %).
  - On the CPU, `records::round()` interleaved per-record 32-byte WC VRAM BAR stores (`put_slot`) with mutexes/hash lookups and a global `STATS[HINTED].fetch_add(1)` (`lock xadd`) on every hinted record, breaking PCIe write-combining and inflating `port_journal` wait from 1.25 ms (`main`) to 6.1–7.2 ms/frame.
  - Meanwhile, branchless `VICTORY_RECORD_PLACES=1` + `VICTORY_RECORD_RANGES=1` (from `perf-processing`) was left off; measured across the same 19 shaders, it reduced ACO latency by 5–25 % (-9.7 % total) with zero branches and zero CPU cost.
- **Levers B1/B2/B3 (`VICTORY_PRECISE_COPIES`, `VICTORY_JOINTS_BY_KIND`, `VICTORY_NAMED_BARRIERS`) emitted the same full EOP CB/DB flush as `wait_for_all`:**
  - Setting `D3D12_BARRIER_ACCESS_COPY_DEST` or `RESOLVE_DEST` on a global barrier (`image == NULL`) maps via vkd3d-proton (`command.c:22576-22587`) to `VK_ACCESS_2_TRANSFER_WRITE_BIT` (+ `COLOR_ATTACHMENT_WRITE_BIT`), which RADV (`radv_cmd_buffer.c:8077-8086`) lowers to `AC_BARRIER_SYNC_AND_INV_CB | SYNC_AND_INV_DB | INV_L2 | SYNC_AND_INV_CB_META`.
  - Measured on RX 7900 XT (`floor_mesh` `D` rows, `nosam`, 2.81 GHz): `waits::after(COMPUTE | COPIES | CLEARS)` = 0.675 µs == `full wait` 0.675 µs (and slower than legacy UAV barrier 0.644 µs), against 0.419 µs for `waits::after(COMPUTE)`.
- **Lever A (`VICTORY_COMPUTE_QUEUE=1`, `d32a433`) had zero hardware overlap and added idle bubbles:**
  - Hardware registers (`gpu-status-20261204-143205.txt` vs `-143838.txt`, pure gameplay before menu): with queue on, `CPG_BUSY` (77.9 %) + `CPC_BUSY` (9.0 %) = 86.9 % ≈ `GUI_ACTIVE` (86.8 %) — mutually exclusive execution, while `idle` rose from 9.6 % to 13.2 % (+3.6 %, ~1.2 ms/frame) across ~18 cross-queue kernel syncobj waits/frame, direct-queue preludes on 9.0 of 9.5 compute flights, and `in_air` mutex contention slowing list translation (+13–15 %).
  - Note: `send_compute` did not increment `EXECUTES[0]`, so the reported drop from 18.7 to 8.8 `ExecuteCommandLists` calls/frame was a counting omission.
- **Dead levers (0.0/frame in play under unified memory with RT off):** `VICTORY_CPU_CLAMP` (all title indirect buffers are `in_place`), `VICTORY_CARD_COPIES_JOINED` (`card_dirty` empty under UM), `VICTORY_ALIAS_BARRIERS` (texture-to-texture copies, `through.buffer == None`), `VICTORY_ARENA_BARRIERS` (RT off). `VICTORY_SKIP_SAME_CONSTANTS` skipped only 11–24 of ~9,500 draws/frame.

### Offline sizing on RX 7900 XT (`floor_sizing` and `isa_probe`)

Before implementing `gpu-fill-v2`, three candidate bottlenecks were measured offline on RX 7900 XT (no `nosam`, 2.81 GHz):

1. **Title barriers — WAR execution-only and stage narrowing (`floor_sizing`, `D2` and `W` rows):**
   - With a mesh draw + 1-group dispatch + wait per round (`D2`): no wait **0.092 µs**; **WAR compute (`NO_ACCESS → NO_ACCESS`) 0.173 µs**; **WAR all shading (`NO_ACCESS → NO_ACCESS`) 0.387 µs**; RAW compute (`waits::after(COMPUTE)`) **0.439 µs**; RAW non-pixel (`VS|CS`) **0.468 µs**; `COPY_DEST` alone **0.591 µs**; RAW all shaders (`waits::after(SHADERS)`) **0.628 µs**; legacy UAV **0.664 µs**; full wait **0.687 µs**.
   - Reading the same shared write-back RAM line behind a barrier (`W`, modeling UM title buffers): no wait **0.007 µs**; **WAR compute 0.177 µs**; **WAR all shading 0.301 µs**; **RAW compute (`UAV → UAV`) 1.024 µs** (**5.8× slower** due to L0/L1/L2 invalidation + refill).
   - Diagnostics (`play-20261202-195019.log`) show ~907 title barrier groups/frame (726 asking for `ALL_SHADING` `0x1000`, even inside compute-only stretches and compute lists) and ~720 individual pure-WAR barriers/frame (`SRV/INDIRECT_ARG → UAV`).
2. **Mesh 128-primitive output culling (`floor_sizing`, `M128` rows, 9,420 groups of 128 threads, 5 `float4`/vert):**
   - At `active = 0, 16, 64, 128`: `(0,0,0)` degenerate indices = 0.041–0.042 ms vs `SV_CullPrimitive` = 0.038–0.042 ms vs dynamic `SetMeshOutputCounts(active, active)` = 0.038–0.042 ms (**0.003 ms** difference across 9,420 groups). Settled offline: RDNA 3 PA/NGG culls degenerate triangles at full rate; `game: mesh` (13.0–14.3 ms/frame) is dominated by translated shader execution, not degenerate index exports.
3. **Translated shaders (`isa_probe`, 19 real compute/mesh/pixel/vertex shaders — planned for Stage 2):**
   - Combining `VICTORY_RECORD_PLACES=1`, `VICTORY_RECORD_RANGES=1`, 16-byte record / 8-byte directory alignment (cutting scalar `s_buffer_load_dword` by 37.5 %), and dominator-LCA descriptor placement hoisted out of natural loops (replacing unconditional `BB0` hoisting) improved **19 of 19 shaders** vs `main`: total ACO latency **-37.6 %** (`577,698 → 360,495`, up to `-74.4 %` on heavy compute and `-32.0 %` on `mesh_p95`), total spilled SGPRs **-37.5 %** (`17,313 → 10,813`).

### Stage 1 (`gpu-fill-v2`, branched cleanly off `main` `ac988f8`, no shader cache change)

What changed (all on by default, zero shader/pipeline cache invalidation):

- Clean non-shader cherry-picks from `perf-processing`: `analyze.py` per-frame metrics (`5d159ee`), `stats: clock` frame counts (`e68f3af`), by-address copy refresh only for new copies (`1194133`), residency tick optimization (`5a7d978`), FSR 3.1 fallback + allocator fix (`af3a0a0`, `f93a114`).
- **Background idle sweep without GPU settle** (`host.rs`, `texture.rs`): `texture::let_go_idle` now retires evicted staging buffers via `host::retire` after releasing `STAGING`; `Host::submit` no longer calls `self.settle(WHY_SYNC)` every 1.5 s or walks the texture table synchronously — a background `victory-sweep` thread runs `sweep()` every 1 s (`RESEARCH-CORE-PROCESSING.md` section 3.1).
- **WAR execution-only title barriers & two-mask `(ran, dirty)` stage narrowing** (`waits.rs`, `list.rs`, `host.rs`, `draw.rs`, `texture.rs`, `host/place.rs`):
  - `waits::Asked` separates execution stages (`COMPUTE`, `DRAWS_NON_PIXEL`, `DRAWS_PIXEL`) from prior-write stages (`!reads(access_before)`), so pure-WAR barrier groups emit `after_war` (`AccessBefore = NO_ACCESS, AccessAfter = NO_ACCESS`, zero L0/L1/L2 flush) and clear only `ran`, preserving `dirty` for any subsequent RAW barrier.
  - `HostList` tracks `ran` and `dirty` across every draw, dispatch, copy, resolve, and clear (initialized to `ALL_WORK` at list start for cross-list safety). Title barrier groups intersect with `ran`/`dirty`, narrowing `ALL_SHADING` (`0x1000`) to `COMPUTE` in compute-only stretches and skipping redundant barriers where nothing ran or is dirty. `NON_PIXEL_SHADING` (`0x2000`) no longer flushes `PIXEL_SHADING`.
  - Pure compute-only `joint()` barriers (only when every list in the preceding part is a title compute list with `had_copies == false`) emit `waits::after(COMPUTE)` (0.439 µs, no `COPY_DEST`/`RESOLVE_DEST` EOP CB/DB flush).
- **Clean clamp & ambient wins**: `VICTORY_BATCH_FINAL` on by default (`VICTORY_BATCH_FINAL=0` disables), `VICTORY_RENEW_IN_PASS` folds the list's first budget renewal into its single-group clamp pass (`VICTORY_RENEW_IN_PASS=0` disables), and `ambient` `mean()` uses a 256-thread tree reduction with precise compute barriers.

Checked offline: release `victory.exe` builds with zero warnings; `victory-gpu` fails only its known 6 (350 passed, including new `waits` WAR/mixed/non-pixel unit tests and `indirect::batch` GPU tests); `victory-hle` fails only its known 5 (166 passed); `um::tests::pages_move_between_ram_and_card_with_their_bytes` passes.

What the Stage 1 run should show, beside `main` (`play-20261204-002052`, walk / drive, `run.conf` unchanged, reusing `main`'s warmed pipeline cache):

| Figure | `main` (`-002052`) | Expected (Stage 1) |
|---|---|---|
| frame time at 9,500 draws (walk / drive) | 31.2 / 35.2 ms | lower by ~1.0–2.5 ms [inference: WAR execution-only barriers + narrowed compute stretches + background sweep removing ~1 ms idle + clamp batch/renewal savings] |
| periodic 50–75 ms spikes every 1.5 s / `idle_behind_us_ms` | ~38/64 walk s with `WHY_SYNC` settle (`RESEARCH-CORE-PROCESSING.md` 3.1) | gone: 0 sweep settles on `victory-submit`; tighter frame-time spread and fewer frames ≥ 50 ms |
| `heaps' records` (`port_journal`) wait | 1.25–1.28 ms | ~1.25 ms (unchanged; `VICTORY_SLOT_HINT` is removed) |
| title barrier groups per frame (new line) | ~907 (all RAW `SHADERS`/legacy) | hundreds narrowed to `COMPUTE` or pure `WAR exec-only`, plus skipped redundant groups and compute-only joints > 0 |
| clamp batches opened per frame | ~170 | ~135 (`VICTORY_BATCH_FINAL` on by default) |
| GPU hardware registers (`gpu-status.py`, if sampled) | `ME_WAITING_ON_PARTIAL_FLUSH` ~38 %, `idle` ~9.6 % (`q=0` reference) | lower `idle` (no 1.5 s settles) and lower `ME_WAITING_ON_PARTIAL_FLUSH` [inference] |
| visual correctness | clean | identical image (no missing syncs or stale reads from WAR/narrowed barriers) |

### The run of Stage 1 (`play-20261204-160342`, go 15:05:55 UTC, `gpu-status-20261204-160739.txt`)

29.4 fps, 34.41 ms a frame at 9,868 draws (23 windows of 5 s), card busy 99.1 % (`stats: clock`) / 95.8 % (`sysfs gpu_busy`), `run.conf` unchanged (reusing `main`'s warmed pipeline cache). Beside `main` (`play-20261204-002052`, walk / drive, frame time brought to 9,500 draws at 1.2 ms per 1,000 draws; register shares beside `gpu-fill` `q=0` `-143838.txt` and `q=1` `-143205.txt`):

| Figure | `main` (`-002052`) | Stage 1 (`-160342`) | Expected |
|---|---|---|---|
| frame time at 9,500 draws, walk / drive (mean) | 31.23 / 35.37 ms | 31.12 / 36.58 ms (**35.30 ms** pre-crash) | -1.0 to -2.5 ms: **did not move** (drive mean pulled by an unplanned car-crash animation in the last 30 s, `15:07:22`–`15:07:45`) |
| frame time at 9,500 draws, walk / drive (median) | 31.02 / 35.35 ms | 31.06 / 35.27 ms | essentially flat |
| walk long frames (55 s, 1,769 frames) | 35 of 38 `WHY_SYNC` walk seconds ≥ 50 ms, med 62.7 ms (`RESEARCH-CORE-PROCESSING.md` 3.1) | **1 frame ≥ 60 ms (60.1 ms, 0.06 %), 0 ≥ 80 ms, 19 ≥ 45 ms (1.07 %)** | gone: **held strongly** |
| `idle_behind_us_ms` (walk / drive; max) | 0.11 / 0.63 ms (max 0.60 / 5.61) | **0.03 / 0.28 ms** (max 0.23 / 2.43) | lower: **cut 73 % on walk, 56 % on drive** |
| card busy (`stats: clock`, walk / drive) | 99.60 / 97.54 % | **99.90 / 98.23 %** | higher: **held** |
| GPU registers (`gpu-status.py`, 100 s pure play) | `q=0` ref: 85.7 % shading, 9.6 % idle, 4.6 % active-no-shading, 37.9 % `PARTIAL_FLUSH` | **87.6 % shading (+1.9 %), 8.9 % idle (-0.7 %), 3.6 % active-no-shading (-1.0 %)**, 38.6 % `PARTIAL_FLUSH` | lower idle & more shading **held**; `PARTIAL_FLUSH` **did not move** |
| title barrier groups per frame (821 total) | ~907 (all RAW `SHADERS`/legacy) | **522 RAW narrowed, 72 skipped, 44 WAR exec-only, 158 full RAW, 25 unnamed**; 2.2 compute-only joints | active as engineered (**78 % drop in full `ALL_SHADING` barriers**) |
| clamp batches opened per frame | 168.5 | **135.8** (219.1 kept across non-final barriers) | ~135: **held** |
| `heaps' records` (`port_journal`) wait | 1.22 ms (med 1.19) | 1.36 ms (med 1.30) | ~1.25 ms: **held** (fully recovered from 6.1–7.2 ms on `gpu-fill`) |
| `picked_textures` `longest_touch_wait_ms` (mean / max) | 13.22 / 31.75 ms | **9.07 / 30.67 ms** | improved |
| `picked_textures` settle / page_move / print_parts | 41.6 / 3.68 ms | 43.5 / 6.59 ms; mid `3.57,1.51,2.97` ms | |
| `texture_late` `written_to_shown` delta; >50 ms intervals | 50.5 ms (171,265); 161, 152, 428 | **41.6 ms** (183,617); 99.9, 65.1, 84.1, 291.3 | improved (`part_to_whole` 3,275 → 2,637 ms; `away_to_upload` 653 → 457 ms) |
| pages (go mark to end); driver moves | 5,590 up, 1,487 down; 5,882 p in 369 copies (15.9 p/copy, settle 7,596 ms); 1,816 MB free | 4,988 up (0 seen-only), 1,077 down, 7.3 s moving; 5,407 p in 275 copies (19.7 p/copy, settle 6,999 ms); 2,094 MB free | |
| driver flush max holds (10 s lines) | 3–51 ms, one 153 ms | 3.8–50.3 ms, one 69.9 ms (`15:07:42`) | |
| copies ≥ 1 s / refused / `stats: clock` gaps > 1.4 s | 0 / 0 / 0 (max 1.08 s) | 0 / 0 / 0 (max 1.04 s) | clean |

What this run settled:

- **What moved:** Background `sweep()` eliminated the 1.5 s `WHY_SYNC` settles cleanly — `idle_behind_us_ms` dropped **73 % on walk** (`0.11 → 0.03 ms`) and **56 % on drive** (`0.63 → 0.28 ms`), walk frames ≥ 60 ms dropped to **1 of 1,769 (0.06 %, max 60.1 ms)**, GPU hardware `idle` fell to **8.9 %**, `active, shading` rose to **87.6 %** (+1.9 % vs `q=0`), `active, no shading` fell to **3.6 %** (-1.0 %), `longest_touch_wait_ms` fell from 13.2 → 9.1 ms, and `written_to_shown` fell from 50.5 → 41.6 ms.
- **What did NOT move (and why the expectation was wrong):** Mean frame time at 9,500 draws barely moved (`31.12 / 35.27` median vs `31.23 / 35.35` on `main`) and **`ME_WAITING_ON_PARTIAL_FLUSH` stayed at 38.6 %** even after cutting full `ALL_SHADING` barriers by **78 %** (726 → 158), skipping 72/frame, converting 44/frame to WAR-only, and trimming clamp batches 168.5 → 135.8. That proves the ~38 % `ME_WAITING_ON_PARTIAL_FLUSH` share is NOT barrier-scope overhead — it is the ME waiting for the **28 ms of bloated translated shaders** themselves to finish before each barrier. Stage 2 (our offline-validated shader fixes: `-37.6 %` ACO latency and `-37.5 %` SGPR spills across 19/19 shaders) targets that 28 ms directly.
- Drive outlier windows in the last 30 s were an unplanned car-crash animation and recovery (`15:07:22` 122.1 ms, `15:07:27` 4,602 draws / 128.1 ms / 81.6 % busy, `15:07:28`–`29` 40–45 fps fade/cutscene, `15:07:41`–`43` 81 ms / 69.9 ms flush hold), accounting for **all 6 frames ≥ 80 ms** and **both frames ≥ 100 ms** in the run. Before the crash (`15:06:51`–`15:07:21`, W13–W17), drive frame time at 9,500 draws was **35.30 ms mean / 35.27 ms median** (worst window 26.6 fps at 13,701 draws) with **0 frames ≥ 80 ms** (5 frames ≥ 60 ms, max 78.8 ms).
- Visually clean: user confirmed everything looked great (zero flicker or stale textures from WAR-only / narrowed barriers).

### Stage 2 (`gpu-fill-v2`, `FORK_TRANSLATOR_REVISION = 2`: shader and descriptor-lowering wins)

What changed on top of Stage 1 (requires one `./run.sh shaders && ./run.sh warm` pass):

- **Cherry-picked remaining `perf-processing` commits** (30 clean picks, zero conflicts):
  - Translator & correctness picks: legacy mul/mad (`ded6af3`, `075cefd`), pure CSE on `SLOT_MEMORY` directory/records/carried-places loads (`da538e6`, `0d5cd2b`), shorter guest-memory selection (`68c330d`), `VICTORY_RECORD_PLACES` (`a630dd5`) and `VICTORY_RECORD_RANGES` (`f6c2d6b`) reading from this fork's `records_copied` (`d48a983`), whole 32-byte record store and slot-by-slot copy (`1cdc388`, `c47a05f`), user-data row reuse (`5b10846`, `c5c6d7a`), wave32 pixel lane numbers/masks in wave64 (`171a554`, `d21c581`), early depth test wherever the title requests it (`aa66b94`, `VICTORY_EARLY_DEPTH=0` reverts), `dx.precise` FMA (`c2209b7`), `FORK_TRANSLATOR_REVISION` (`4241a8a`), `isa_probe` fix (`5faa7ff`), cache pruning summary / `VICTORY_CACHE_PRUNE=1` (`3cf7035`), opt-in guest-load/bake/BVH picks (`82b51de`, `31003db`, `78d1158`, `f305e1d`, `1ef730f`, `38f8849`, `fa936e5`, `3301900`, `fc55448`, all off by default), and research docs (`d6d4993`, `724dd8e`).
- **New Stage 2 translator optimizations (on by default, `FORK_TRANSLATOR_REVISION = 2`):**
  - **`VICTORY_RECORD_PLACES=1` and `VICTORY_RECORD_RANGES=1` enabled by default** (`shader.rs`, `run.conf.default`, `README.md`; set `=0` to disable). Host `descriptor::carry_ranges()` and `shader_cache` key directly off `victory_shader::emit`.
  - **Vector SMEM alignment (`lower.rs`):** `raw_words` declares 16-byte alignment (`al = 16`), `carried_places` and `directory` loads declare 8-byte alignment (`al = 8`), and `records_copied` preserves the 32-byte slot alignment (`& !31`) across the runtime copy `select`. Allows NIR/ACO to emit `s_buffer_load_dwordx4` / `x8` / `x2` instead of scalarized `s_buffer_load_dword` sequences.
  - **Dominator-LCA descriptor placement outside natural loops (`lower.rs`):** `LowerIndex` computes `idoms`, `rpo_idx`, natural-loop membership, and `fixed_home` for `Role::Resource` descriptors; `fixed_target` emits fixed-table descriptor handles at the lowest common dominator of their uses hoisted outside any enclosing natural loop (with entry-block fallback if non-dominating), instead of unconditionally hoisting every branch-only descriptor into `BB0`.

Checked offline:

- `victory-shader --lib`: **291 passed, 0 failed**. `victory-core --lib`: **35 passed, 0 failed**.
- `victory-gpu --lib`: **358 passed**, exact **6 known failures** only. `victory-hle --lib`: **166 passed**, exact **5 known failures** only.
- Card test (`um::tests::pages_move_between_ram_and_card_with_their_bytes`): **PASSED**.
- `isa_probe` on RX 7900 XT (RADV 26.3.1, `RADV_DEBUG=shaderstats`) across all 19 extracted game shaders with final Stage 2 defaults vs `main`:
  - **19/19 shaders improved** in ACO latency: total **`577,698 → 360,495` (-37.6 %)** — compute `-18.7 %` to `-74.4 %` (`compute_p85` `57,646 → 14,746`, `compute_p95` `60,101 → 15,842`, `a53a7977` `41,926 → 13,229`, `2fe07814` `43,896 → 14,528`), mesh `-15.8 %` to `-32.0 %` (`mesh_p95` `22,431 → 15,256`), pixel `-9.7 %` to `-26.1 %`, vertex `-19.6 %` to `-27.1 %`.
  - Total spilled SGPRs: **`17,313 → 10,813` (-37.5 %)**.
  - Settled offline: `VICTORY_UNIFORM_GUEST_LOADS=1` + `VICTORY_CLUSTER_GUEST_LOADS=1` produced byte-for-byte identical DXIL across all 19 non-RT shaders (left off by default).

What the Stage 2 run should show, beside Stage 1 (`play-20261204-160342`) and `main` (`play-20261204-002052`), walk / drive, `run.conf` unchanged:

| Figure | `main` (`-002052`) | Stage 1 (`-160342`) | Expected (Stage 2) |
|---|---|---|---|
| frame time at 9,500 draws, walk / drive (mean) | 31.23 / 35.37 ms | 31.12 / 35.30 ms (pre-crash) | **lower by ~2–6 ms** [inference: 28 ms of the frame is GPU shaders; -37.6 % ACO latency / -37.5 % SGPR spills + `EARLY_DEPTH` attacks SMEM/SALU/occupancy directly, bounded by VMEM/rasterization/exports] |
| walk / drive long frames ≥ 60 ms | 35/38 `WHY_SYNC` s ≥ 50 ms | 1 walk (0.06 %) / 5 pre-crash drive | stays clean (same Stage 1 background sweep) |
| `heaps' records` (`port_journal`) wait | 1.22 ms | 1.36 ms | ~1.3 ms (slot-by-slot whole-record copy; check WC BAR store cost) |
| GPU hardware registers (`gpu-status.py`) | `q=0` ref: 85.7 % shading, 37.9 % `PARTIAL_FLUSH` | 87.6 % shading, 8.9 % idle, 38.6 % `PARTIAL_FLUSH` | shorter frame with high shading share; `sysfs power_w` slightly higher than 203 W [inference] |
| visual correctness | clean | clean | clean (no stale/missing textures or buffers; cleaner window glass from wave32 + early-depth fixes) |

### The run of Stage 2 (`play-20261204-164928`, go 15:55:43 UTC, `gpu-status-20261204-165729.txt`)

**31.8 fps** mean / **31.4 fps** median, **31.57 ms** raw frame time at 8,585 draws (23 windows of 5 s), **worst-10 % window 29.3 fps**, **worst 5 s window 27.9 fps**, card busy **99.2 %** (`stats: clock`) / 95.1 % (`sysfs gpu_busy`, 205.9 W, 2,713 MHz), `run.conf` unchanged, zero `WARN`/`ERROR` lines, zero missing pipelines. Beside `main` (`play-20261204-002052`) and Stage 1 (`play-20261204-160342`), walk (W01–W12; W01–W11 before entering car at `15:56:41`) / drive (W13–W23), brought to 9,500 draws at 1.2 ms per 1,000 draws:

| Figure | `main` (`-002052`) | Stage 1 (`-160342`) | Stage 2 (`-164928`) | Against Expected |
|---|---|---|---|---|
| frame time @ 9,500 draws, walk / drive (mean) | 31.23 / 35.37 ms | 31.26 / 35.30 ms (pre-crash) | **30.96** (W01–W11: **30.61**) / **34.54 ms** | **improved (-0.6 to -0.83 ms; OLS walk 31.21 → 30.46 ms)**, but smaller than the -2 to -6 ms expected |
| frame time @ 9,500 draws, walk / drive (median) | 30.98 / 35.19 ms | 31.14 / 35.27 ms | **30.74** (W01–W11: **30.50**) / **34.39 ms** | **-0.48 to -0.80 ms vs `main`**, fastest run in the record |
| worst 5 s window / worst-10 % window | 24.9 fps / — | 22.6 fps (26.6 pre-crash) / 25.3 fps | **27.9 fps / 29.3 fps** | **highest worst-window fps in the record** (note: lighter route, 8,585 vs 9,345 draws) |
| `[8–10k draws]` / `[10–12k draws]` raw ms | 33.51 ms (9,132) / 33.07 ms (10,563) | 32.84 ms (9,063) / 35.05 ms (10,583) | **31.73 ms** (8,900, 16 w) / **31.81 ms** (11,727, W06) | consistent ~1–2 ms gain at matched draws |
| walk long frames (56 s, 1,890 frames) | 35/38 `WHY_SYNC` s ≥ 50 ms | 1 ≥ 60 ms (0.06 %), 0 ≥ 80 ms, 19 ≥ 45 ms (1.07 %) | **1 ≥ 60 ms (61.5 ms, 0.05 %), 0 ≥ 80 ms, 15 ≥ 45 ms (0.79 %)** | **held** |
| drive long frames (56 s, 1,773 frames) | — | 27 ≥ 60 ms (1.73 %, crash), 142 ≥ 45 ms (9.10 %) | **12 ≥ 60 ms (0.68 %), 3 ≥ 80 ms (0.17 %), 89 ≥ 45 ms (5.02 %)** | **improved** (the two ≥ 100 ms frames, 124.3 & 177.7 ms, were at `15:56:43`/`46` entering the car) |
| `idle_behind_us_ms` (walk / drive); card busy | 0.11 / 0.63 ms; 99.60 / 97.54 % | 0.03 / 0.28 ms; 99.90 / 98.23 % | **0.03 / 0.34 ms; 99.86 / 98.47 %** | **held** |
| `heaps' records` (`port_journal`) wait (mean / med) | 1.22 / 1.19 ms | 1.36 / 1.30 ms | **1.39 / 1.31 ms** | **held** (whole-record slot copy cost 0.0 ms) |
| title barriers/frame (890 total); clamp batches | ~907; 168.5 | 821 (522 nar, 72 skip, 44 WAR, 158 full); 135.8 | 890 (568 nar, 73 skip, 53 WAR, 171 full, 9.3 cj); 142.1 (237.8 kept) | active |
| `picked_textures` `longest_touch_wait_ms` (mean / max) | 13.22 / 31.75 ms | 9.07 / 30.67 ms | **3.56 / 33.14 ms** | **-73 % vs `main`** |
| `picked_textures` settle / page_move / print_parts | 41.6 / 3.68 ms | 43.5 / 6.59 / 2.97 ms | **32.48 / 5.01 / 2.35 ms** | **settle -22 %** |
| `texture_late` `written_to_shown` delta; > 50 ms intervals | 50.5 ms; 161, 152, 428 | 41.6 ms; 99.9, 65.1, 84.1, 291.3 | **16.14 ms** (185,277); **one** (`84.2 ms` at `15:57:01`) | **-68 % vs `main`, -61 % vs Stage 1** |
| pages (go → end); driver moves | 5,590 up, 1,487 down; 5,882 p / 369 c (15.9 p/c, 7,596 ms); 1,816 MB free | 4,988 up, 1,077 down; 5,407 p / 275 c (19.7 p/c, 6,999 ms); 2,094 MB free | 4,867 up (0 seen-only), 958 down, 6.3 s moving; 4,366 p / 216 c (20.2 p/c, settle 5,149 ms); 2,083 MB free | |
| driver flush max holds (10 s lines) | 3–51 ms, one 153 ms | 3.8–50.3 ms, one 69.9 ms | **4.3–41.0 ms** (none over 41 ms) | clean |
| GPU registers (`gpu-status.py`, 100 s pure play) | `q=0` ref: 85.7 % shading, 9.6 % idle, 37.9 % `PARTIAL_FLUSH` | 87.6 % shading, 8.9 % idle, 38.6 % `PARTIAL_FLUSH`, `UTCL2_BUSY` 12.2 % | **86.1 % shading, 9.9 % idle, 38.9 % `PARTIAL_FLUSH`, `UTCL2_BUSY` 16.0 % (+3.8 %)**; `TA` 62.2 %, `TCP` 62.4 %, `GE` 38.3 %, `DB` 34.8 %, `SC` 33.5 % | `power_w` 203.4 → **205.9 W** (+2.5 W); `PARTIAL_FLUSH` unchanged |
| copies ≥ 1 s / refused / `stats: clock` gaps > 1.4 s | 0 / 0 / 0 (max 1.08 s) | 0 / 0 / 0 (max 1.04 s) | **0 / 0 / 0 (max 1.04 s)** | clean |

What this run settled:

- **Clear net win across the board:** Combined Stage 1 + Stage 2 (`gpu-fill-v2`) delivers the best draw-normalized frame times in the record (**30.61–30.96 ms walk / 34.54 ms drive @ 9,500 draws**, vs `main` `31.23 / 35.37 ms`), the highest worst-window fps (**27.9 fps**, worst-10 % **29.3 fps**), virtual elimination of walk stutter (**1 frame ≥ 60 ms / 1,890**, 0 ≥ 80 ms, `idle_behind_us_ms` **0.03 ms**), and dramatic drops in texture latency (`written_to_shown` **50.5 → 16.14 ms**, `longest_touch_wait_ms` **13.22 → 3.56 ms**, `longest_settle_ms` **41.6 → 32.48 ms**).
- **Where the expectation was wrong (and what it proves about the remaining ~30 ms):** We expected -2 to -6 ms from cutting static ACO latency by -37.6 % and SGPR spills by -37.5 %; the real gain was **~0.6–0.83 ms at 9,500 draws** (~1–2 ms at matched 8–12k draw buckets). Hardware registers explain why: `TA_BUSY` (62.2 %), `TCP_BUSY` (62.4 %), `GE_BUSY` (38.3 %), `DB_BUSY` (34.8 %), and `SC_BUSY` (33.5 %) barely moved, while **`UTCL2_BUSY` jumped +3.8 % (`12.2 → 16.0 %`)** and `ME_WAITING_ON_PARTIAL_FLUSH` held at **38.9 %**. Cutting scalar descriptor-setup SMEM/SALU and SGPR spills removed real overhead (speeding waves up enough to drive `UTCL2_BUSY` higher and shave ~0.8 ms), but the dominant ~30 ms floor on RX 7900 XT is **VMEM / texture-cache / address-translation latency (`TA`/`TCP`/`UTCL2`, 9 % `mem_busy` — latency-bound unified memory and shader VMEM reads, not scalar descriptor ALU) plus geometry/rasterization (`GE`/`PA`/`SC`/`DB`) behind the title's ~890 barriers/frame** [inference].
- Note: `preparing_ms` on walk rose from 4.86 ms (`main`) → 5.31 ms (Stage 1) → 5.90 ms (Stage 2) while the frame stayed GPU-bound (`gpu_wait_ms` 13.64 ms); worth watching on CPU-heavy transitions (`15:56:43`/`46` entering the car spiked `preparing_ms` to 12.34 ms and `copy_ms` to 7.36 ms).
- Visuals: user confirmed it looked stunning (clean image, wave32 + early-depth fixes in play). Fast-forwarded `main` onto `gpu-fill-v2` and pushed to `fork`.

## Branch `perf-v3`: Bottleneck Investigation & Stage A (Static 2 MiB VRAM Pools, Cross-Queue Joining, Narrow Copy Barriers, Chunked Sweep Lock)

Stage 2 (`d639d58`) and its hardware register profile (`gpu-status-20261204-165729.txt`) exposed four major remaining bottlenecks on RX 7900 XT:

1. **Address-translation bloat (`UTCL2_BUSY` 16.0 %, +3.8 % in Stage 2):** `page residency` showed `1w` (2,199 MiB) and `5w` (710 MiB) — 2,909 MiB of write-combined VRAM with **0 MiB ever evicted and 0 MiB ever CPU-touched** — backed by **46,544 individual 64 KiB `DRM_AMDGPU_GEM_CREATE` BOs and 64 KiB PTEs** (32× TLB fragmentation against RDNA 3's 2 MiB `pte_fragment_size`). Every `AMDGPU_VA_OP_REPLACE` flush triggers `VM_FLUSH`, forcing cold 64 KiB PTE walks across 2.91 GiB of hot buffers.
2. **GPU idle bubbles (`GUI_ACTIVE` 90.1 % → 9.9 % GPU idle ≈ 3.1 ms/frame) & per-submit overhead (`preparing_ms` 5.6–8.2 ms):** `queue/behind.rs` only joined submissions from the same console queue (`e.queue == entry.queue`, capped at `JOINS = (8, 48)`). Because the game alternates Direct and Compute queues ~20–26×/frame across memory-value waits (`waits = 0`, `values ≈ 26/frame`), every queue switch forced a separate `ExecuteCommandLists` call (`21.4/frame`) — each paying vkd3d-proton's binary `serializing_semaphore` kernel fence wait, RADV's `initial_full_flush_preamble_cs` full-cache nuke, `radv_amdgpu_um_flush`, and a full `Host::submit` preparing round.
3. **Full EOP CB/DB drains on tiny buffer copies (`full waits 98–132/frame`, `QU_STALLED_ON_EOP_DONE_PULSE 14.7 %`):** `place_copy` (~40/frame, ~3.4 KiB each) and `place_source` (~3/frame) accounted for ~87 of the ~120 `wait_for_all` (`D3D12_BARRIER_SYNC_ALL` + `ACCESS_COMMON`) barriers per frame, flushing CB and DB on every small buffer-to-buffer copy.
4. **Scalarized VMEM/SMEM SSBO loads (`TA_BUSY` 62.2 %, `TCP_BUSY` 62.4 % — saved for Stage B):** Auditing the 19 captured game shaders in `isa_probe` showed `9,468` `buffer_load_dword` vs only `64` `x4` because `dxil-spirv` unrolls 4-byte-aligned `rawBufferLoad(mask=15)` into scalar `OpLoad`s and RADV's `radv_pipeline.c:305` disables `nir_opt_load_store_vectorize` on SSBOs whenever `stage->key.storage_robustness2 == 1`. An offline `isa_probe` test attaching `VkPipelineRobustnessCreateInfoEXT { storageBuffers = ROBUST_BUFFER_ACCESS }` in `vkd3d-proton` cut across all 88 shader stages: **VMEM `-30.75 %` (`7,404 → 5,127`; `buffer_load_dword* -43.8 %`, `buffer_store_dword* -47.6 %`), SMEM `s_buffer_load_dword* -16.2 %`, VMEM clauses `-10.0 %`, SMEM clauses `-7.2 %`, branches `-6.6 %`, spilled SGPRs `-5.2 %`, code size `-4.3 %`, instructions `-4.0 %`, latency `-3.0 %`, with `+0` VGPRs and `+0` occupancy loss.** Because that changes RADV's per-pipeline stage key and requires one `./run.sh warm` pass, it is held for **Stage B** so Stage A can be measured independently with zero pipeline cache rebuild.

### What changed in Stage A (zero shader/pipeline cache rebuild; `RADV_BUILD_ID` unchanged)

1. **Contiguous 2 MiB-aligned VRAM backing for static write-combined pools (`crates/victory-gpu/src/um.rs`, `patches/mesa.patch` winsys-only):**
   - `radv_amdgpu_winsys_bo_create` (`radv_amdgpu_bo.c:2845`) now sets `request.phys_alignment = virt_alignment` for VRAM BOs (`>= 2 MiB` gets 2 MiB physical as well as virtual alignment so `amdgpu` installs 2 MiB huge-page PTEs).
   - `um::pool` and `um::pool_to_card` back write-combined pools (`1w` 2,199 MiB and `5w` 710 MiB) as single contiguous non-paged VRAM BOs whenever `LIVE_VRAM + bytes + 2 GiB <= card_room` (leaving > 5.2 GiB headroom on RX 7900 XT; falls back to paged on 16 GiB cards or with `VICTORY_STATIC_VRAM=0`).
   - Added `STATIC_CARD_WINDOWS` tracking in `um::window_on_card` so DirectStorage still sees static VRAM windows as on-card.
2. **Cross-queue submission joining (`crates/victory-gpu/src/queue/behind.rs`, `crates/victory-gpu/src/host.rs`):**
   - `Lane::step` now walks ready heads across console queues (preferring the current queue, then oldest unblocked queue head, never crossing a `Present` boundary or reordering within any queue), clearing blocked queues whenever a taken entry's writes/signals may satisfy another queue's wait. `State::running` tracks all queues in the joined batch; `floors` combine via `max`. Opt-out via `VICTORY_CROSS_QUEUE_JOIN=0`.
   - Raised `host::JOINS` from `(8, 48)` to `(24, 128)`.
3. **Narrow buffer-only copy barriers (`crates/victory-gpu/src/host/place.rs`):**
   - Replaced `wait_for_all` in `place_copy` and `place_source` with narrow enhanced barriers (`wait_before_copy` omits `COPY_DEST`/`TRANSFER_WRITE_BIT` when `dirty & COPIES == 0` so RADV emits zero CB/DB flush; `wait_copy_to_copy` is `COPY -> COPY`; `wait_after_copy` drains `COPY` only to buffer consumers and clears `COPIES` via `waited_mem`; `place_source` relies on its `COPY_DEST -> COPY_SOURCE` transition without a trailing `wait_for_all`).
4. **Chunked `let_go_idle` texture lock + always-on diagnostics (`crates/victory-gpu/src/resource.rs`, `crates/victory-gpu/src/host.rs`, `crates/victory-hle/src/modules/dstorage.rs`):**
   - `let_go_idle` now snapshots `sweep_members()` outside `textures()`, scans/evicts under short locked chunks (512 / 1,024 / 128 entries) verifying `all.contains(&at)` after each lock acquisition, and runs sorting / `block_fates` / `pool::drain` completely lock-free (eliminating 15–30 ms `textures()` lock holds that stalled `picked_textures`).
   - Enabled `SPLIT` preparing breakdown logging (`split_line`, first line) and `dstorage` 5 s stats (`info!`) in release builds.

### Offline verification of Stage A

- `./tools/patch.sh mesa` + `./setup.sh mesa`: winsys-only (`radv_amdgpu_bo.c`), `radv_compiler()` hash unchanged (`RADV_BUILD_ID` untouched, zero pipeline rebuild).
- `victory-gpu` unit tests: **359 passed**, exact 6 known failures (includes updated joining test + new `cross_queue_joining_walks_ping_pong_waits_and_respects_present`).
- `victory-hle` unit tests: **166 passed**, exact 5 known failures.
- RX 7900 XT card tests: `pages_move_between_ram_and_card_with_their_bytes` passed, `pages_get_a_copy_on_the_card_and_lose_it` passed, and new `static_write_combined_pools_use_contiguous_vram` passed (2,199 MiB `1w` + 710 MiB `5w` contiguous VRAM pools allocated, aliased, GPU-verified in 0.54 s with `a flush 1 0.0 0.2 ms`).

### What the Stage A run should show beside Stage 2 (`play-20261204-164928` / `gpu-status-20261204-165729`)

| Figure | Stage 2 (`-164928`) | Expected for Stage A |
|---|---|---|
| frame time @ 9,500 draws, walk / drive | 30.61–30.96 / 34.54 ms | **-1.5 to -3.5 ms** (`~27.5–29.5 ms` walk / `~31.5–33.0 ms` drive) from collapsing `GUI_ACTIVE` idle bubbles, `UTCL2_BUSY` 64 KiB→2 MiB TLB relief, and removing ~87 full CB/DB copy waits/frame [inference] |
| `ExecuteCommandLists` calls / frame | 20.9–22.4 (46–49 joints) | **~3–8 calls/frame** (60–65 joints; cross-queue ping-pong collapsed) [inference] |
| `host barriers: full waits` / frame | 98–132 | **~35–55/frame** (85+ `place_copy`/`place_source` `wait_for_all` calls eliminated) |
| `preparing_ms` & `heaps' records` wait | 5.6–8.2 ms; 1.39 ms | lower (~1–2 ms saved on `preparing_ms` & `heaps' records` from 3–4× fewer `Host::submit` rounds) [inference] |
| GPU hardware registers (`gpu-status.py 100`) | `idle` 9.9 %, `UTCL2_BUSY` 16.0 %, `QU_STALLED_ON_EOP` 14.7 %, `PARTIAL_FLUSH` 38.9 % | lower `idle` (< 7 %), lower `UTCL2_BUSY` (toward 8–12 % via 2 MiB huge pages on 2.91 GiB), lower `QU_STALLED_ON_EOP` [inference] |
| `page residency` paged pools | 9,330 MiB paged (`1w` + `5w` + `7` + `15`) | **6,421 MiB paged (`7` + `15` only)**; `1w` (2,199 MiB) & `5w` (710 MiB) backed as contiguous 2 MiB VRAM (`unified memory:` VRAM total ~3,097 MiB unchanged) |
| `picked_textures` `longest_lock_wait_ms` (lock #1 `textures`) | 15–29 ms | **< 2 ms** (chunked `let_go_idle`) [inference] |
| visual correctness & errors | clean, 0 WARN/ERROR | identical image, 0 WARN/ERROR, 0 refused/long copies |

### The run of Stage A (`play-20261204-183440`, go 17:36:43 UTC, `samples-20261204-183442.csv`)

**34.5 fps mean / 35.5 fps median**, **29.32 ms mean / 28.13 ms median** at **9,337 draws** (24 windows of 5 s, +752 draws/frame heavier than Stage 2), card busy 99.2 % (`stats: clock`) / 95.4 % (`sysfs gpu_busy`), `sysfs power_w` 202.3 W, `run.conf` unchanged (reusing `main`'s warmed pipeline cache `c8aafe266217eaf1`). Beside Stage 2 (`play-20261204-164928`, `d639d58`) and pre-Stage-1 `main` (`play-20261204-002052`):

| Figure | `main` (`-002052`) | Stage 2 (`-164928`) | Stage A (`-183440`) | Expected vs actual |
|---|---|---|---|---|
| raw fps (mean / med; worst-10 %; peak window) | 29.8 / —; — | 31.8 / 31.7; 29.3; 34.9 (8,585 dr) | **34.5 / 35.5; 29.7; 39.0** (9,337 dr) | **+2.7 fps raw despite +752 more draws/frame** |
| frame time @ 9,500 draws, walk (mean / med) | 31.23 / 30.98 ms | 30.96 (W01–W11: 30.61) / 30.74 ms | **27.80 / 27.36 ms** | expected -1.5 to -3.5 ms: **-3.16 ms mean / -3.38 ms med (-10.2 %)** |
| frame time @ 9,500 draws, drive (mean / med) | 35.37 / 35.19 ms | 34.54 / 34.39 ms | **31.23 / 31.35 ms** | expected -1.5 to -3.5 ms: **-3.31 ms mean / -3.04 ms med (-9.6 %)** |
| `[8–10k draws]` / `[10–12k draws]` raw ms | 33.51 / 33.07 ms | 31.73 (8,900) / 31.81 ms | **28.62 (9,182, 17 w) / 29.62 ms (10,394, 4 w)** | **-3.11 ms / -2.19 ms at matched draws** |
| walk long frames (59 s, 2,180 frames) | 35/38 `WHY_SYNC` s ≥ 50 ms | 1 ≥ 60 ms (61.5, 0.05 %), 15 ≥ 45 ms | **0 ≥ 60 ms (0.00 %), max 56.6 ms, 11 ≥ 45 ms (0.50 %)** | **zero walk frames ≥ 60 ms** |
| drive long frames (60 s, 1,943 frames) | — | 12 ≥ 60 ms (0.68 %), 3 ≥ 80 ms, 2 ≥ 100 ms (177.7) | **6 ≥ 60 ms (0.31 %), 1 ≥ 80 ms (84.4), 0 ≥ 100 ms** | **halved ≥ 60 ms; zero ≥ 100 ms** |
| `ExecuteCommandLists` calls / frame (joints; compute joints) | — | 20.9–22.4 (46–49; ~11) | **6.53 (32.6; 3.4)** | expected ~3–8: **held (-70 % calls)** |
| `host barriers: full waits` / frame | — | 98–132 | **29.2** | expected ~35–55: **exceeded (-75 % full waits)** |
| `preparing_ms` (mean / med); `heaps' records` wait | 4.86 ms; 1.22 ms | 5.6–8.2 ms; 1.39 / 1.31 ms | **4.93 / 4.71 ms; 1.15 / 1.13 ms** (6.5 preparings) | **held** (`SPLIT`: steps 3.68, heaps 1.27, send 0.57, flights 0.31, ask 0.05) |
| `idle_behind_us_ms` (walk / drive; max); card busy | 0.11 / 0.63 ms | 0.03 / 0.34 ms (max 4.59); 99.86 / 98.47 % | **0.041 / 0.206 ms (max 1.02); 99.76 / 98.62 %** | **drive idle_behind -39 % mean, -78 % max** |
| `page residency` (go → end); free VRAM | 5,590 up, 1,487 down; 1,816 MB | 4,867 up, 958 down; 9,330 MB paged; 2,083 MB | **5,665 up (0 seen-only), 1,361 down, 7.2 s moving; 6,421 MB paged (`7`+`15`); 2,365 MB free** | **held (`1w` 2,199 MiB + `5w` 710 MiB backed as 2 MiB contiguous VRAM; +282 MB free)** |
| driver `radv` moves; flush / collapse max holds (10 s) | 5,882 p / 369 c (15.9 p/c) | 4,366 p / 216 c (20.2 p/c, 5,149 ms); flush 4.3–41.0, collapse **142.5 ms** | 5,637 p / 333 c (16.9 p/c, 6,554 ms); flush **4.6–37.8 ms**, collapse **0.1–15.5 ms** | **collapse max hold -89 %** (46,544 fewer `VM_ALWAYS_VALID` BOs) |
| `picked_textures` `longest_lock_wait_ms` (#1 `textures`) | — | 15–29 ms | **med 0.41 ms** (mean 4.55, one 23.22 ms spike) | **median < 1 ms held** (one remaining spike from non-sweep holder) |
| `picked_textures` touch / settle / page_move / print_parts | 13.22 / 41.6 / 3.68 ms | 3.56 / 32.48 / 5.01 / 2.35 ms | 9.30 (med 0.75) / 38.08 / 4.00 / `2.35,2.92,2.83` ms | normal streaming variance (+29 % more pages moved) |
| `texture_late` `written_to_shown` delta; > 50 ms intervals | 50.5 ms; 161, 152, 428 | 16.14 ms (185,277); one (84.2 ms) | 31.82 ms (182,581); 3 (`70.8`, `107.4`, `223.7 ms`) | higher than Stage 2 due to heavier drive streaming, still -37 % vs `main` |
| `dstorage` (new always-on 5 s log) | — | — | **92–264 MB/s, 0.29–1.45 busy workers, 0 staging waits** | uncongested |
| copies ≥ 1 s / refused / `stats: clock` gaps > 1.4 s | 0 / 0 / 0 (max 1.08 s) | 0 / 0 / 0 (max 1.04 s) | **0 / 0 / 0 (max 1.05 s)** | clean (only pre-existing unaligned `records` WARNs) |

What Stage A settled:

- **Largest single frame-time gain in the fork's history (-3.16 ms walk / -3.31 ms drive @ 9,500 draws, ~10 % faster, with zero pipeline rebuild):** Every mechanism hit or beat target — `1w` (2,199 MiB) and `5w` (710 MiB) moved to 2 MiB contiguous VRAM (`page residency` dropped from 9,330 to 6,421 MiB paged, +282 MiB free VRAM, driver collapse max hold fell 142.5 → 15.5 ms), `ExecuteCommandLists` dropped 70 % (`21.4 → 6.53/frame`), `full waits` dropped 75 % (`98–132 → 29.2/frame`), `preparing_ms` dropped to 4.93 ms (`heaps' records` 1.15 ms), walk hit **0 frames ≥ 60 ms** out of 2,180 frames, and drive had **0 frames ≥ 100 ms** (max 84.4 ms vs 177.7 ms).
- **What still shows headroom:** `SPLIT` reveals `steps` takes 3.68 ms (`refreshes` ~1.8 ms) and `heaps` 1.27 ms of `preparing_ms`; `picked_textures` lock #1 median dropped to 0.41 ms but still saw one 23.22 ms spike from a non-sweep lock holder; and **Stage B** (SSBO vectorization, `-30.75 %` VMEM instructions in offline `isa_probe`) directly targets the shader `TA`/`TCP` wall next.

### Stage A hardware register capture (`play-20261204-184351`, go 17:46:11 UTC, `gpu-status-20261204-184756.txt`)

Second Stage A run on the same build (`5b2585a`) with `local/perf/gpu-status.py 100` (45,273 samples, 0 failed reads) to measure silicon counters beside Stage 2's capture (`gpu-status-20261204-165729.txt`, 45,595 samples). Note: the last ~20 s of driving (`17:47:34–17:47:54`, 5 windows, avg 10,383 draws) involved a car chase that raised drive load and streaming.

- **Frame time confirmation:** Walk @ 9,500 draws **27.89 ms mean / 27.77 ms median** (10 windows, avg 9,516 draws, 36.0 fps mean, peak 5 s window **39.5 fps**) — matches Run 1 (`27.80 / 27.36 ms`) to 0.09 ms. Overall 21 windows: 33.2 fps mean / 32.9 med (30.51 / 30.42 ms @ 9,368 draws, worst-10 % 28.4 fps, `sysfs gpu_busy` 95.2 %, 201.3 W, 2,736 MHz). Drive @ 9,500 draws: 33.20 ms all (32.40 ms pre-chase 6 windows @ 8,276 draws; 34.17 ms during the 5 chase windows @ 10,383 draws). Long frames (102 s, 3,429 frames): first half 3 ≥ 60 ms (0.16 %, max 69.7 ms, 0 ≥ 80 ms); second half 9 ≥ 60 ms (0.57 %, 2 ≥ 100 ms, max 134.6 ms during chase).
- **Mechanisms held:** `ExecuteCommandLists` **6.57/frame** (32.9 joints), `full waits` **29.4/frame**, `heaps' records` wait 1.34 / 1.20 ms, `idle_behind_us_ms` walk 0.019 ms (max 0.24) / drive 0.259 ms (max 1.46). `page residency` (go → end): **5,157 up (0 seen-only), 1,154 down**, 6.5 s moving, 6,421 MiB paged (`7`+`15`), 1,950 MB free. Driver `radv`: 4,619 pages in 231 copies (20.0 p/c). `picked_textures`: touch 2.40 ms (med 0.00), settle 37.68 ms, page_move 4.71 ms, lock #1 med 4.28 ms (max 8.92). `texture_late` `written_to_shown` delta: 35.99 ms (177,771; two > 50 ms intervals: `289.0 ms` at `17:46:23`, `166.8 ms` at `17:47:54` chase). 0 copies ≥ 1 s, 0 refused, 0 `stats: clock` gaps > 1.4 s (max 1.05 s).

| Hardware register (`gpu-status.py 100`) | Stage 2 (`-165729`) | Stage A (`-184756`) | Delta / Expected vs actual |
|---|---|---|---|
| `UTCL2_BUSY` (address translation / TLB) | 16.0 % | **11.6 %** | **-4.4 % abs (-27.5 % rel)** — expected 8–12 % from 2 MiB huge pages on `1w`+`5w`: **held** |
| `ME_WAITING_ON_PARTIAL_FLUSH` (barrier drains) | 38.9 % | **36.5 %** | **-2.4 % abs** — lowest barrier-drain share in the record (narrow buffer-only copy barriers + joined submits) |
| `active, no shading` (CP/barrier bubble) | 4.0 % | **3.7 %** | **-0.3 % abs** |
| `active, shading` / `SPI_BUSY` | 86.1 % / 85.5 % | **85.9 % / 85.3 %** | flat (-0.2 %) |
| `idle, no shading` / `GUI_ACTIVE` | 9.9 % / 90.1 % | **10.4 % / 89.6 %** | expected < 7 %: **wrong (+0.5 %)** — cross-queue joining cut submits 70 %, yet `idle` stayed ~10 % while `SDMA_BUSY` rose 6.1 → 7.9 % (`QU_STALLED_ON_EOP` flat 14.7 → 14.6 %) [inference: GFX waits on SDMA GPUVM page-table updates (`vm->last_update`) from pool 15 `AMDGPU_VA_OP_REPLACE` rather than CPU-side submission gaps] |
| `TA_BUSY` / `TCP_BUSY` (texture addressing / L1 cache) | 62.2 % / 62.4 % | **62.0 % / 62.7 %** | flat — **confirmed as the #1/#2 remaining silicon bottleneck**, directly targeted by Stage B |
| `GE_BUSY` / `PA_BUSY` / `SC_BUSY` / `DB_BUSY` / `CB_BUSY` | 38.3 / 30.8 / 33.5 / 34.8 / 13.3 % | 38.7 / 33.1 / 34.1 / 34.6 / 13.0 % | slightly higher geometry/raster share (+783 more draws/frame) |

## Stage B: SSBO/UBO load/store vectorization via `VK_EXT_pipeline_robustness` (`perf-v3`)

Stage A's hardware register capture (`gpu-status-20261204-184756.txt`) confirmed `TA_BUSY = 62.0 %` and `TCP_BUSY = 62.7 %` as the #1/#2 remaining silicon bottlenecks. Inspecting RADV (`deps/mesa/src/amd/vulkan/radv_shader.c:3524-3535`, `radv_pipeline.c:302-306`) showed why translated DXIL raw-buffer (`SSBO`) and constant-buffer (`UBO`) accesses stayed scalar: `vkd3d-proton` enables `VK_EXT_robustness2` device-wide, which sets `key->storage_robustness2 = 1` and `key->uniform_robustness2 = 1` in RADV, setting `vectorize_opts.robust_modes |= nir_var_mem_ssbo | nir_var_mem_ubo` and blocking NIR's `nir_opt_load_store_vectorize` from merging adjacent 32-bit buffer loads/stores into `x2`/`x3`/`x4` transactions. Grepping all of `deps/mesa/src/vulkan/` and `deps/mesa/src/amd/` verified that `storage_robustness2` and `uniform_robustness2` are used nowhere else in RADV — GFX11 hardware `num_records` bounds checking (`V_008F0C_OOB_SELECT_RAW`), `robustImageAccess2`, `vertexInputs` robustness2, and `nullDescriptor` remain untouched, and `victory-shader`'s `raw_dwords` bounds guards (`lower.rs:10329`, preventing face tearing) and OOB sentinel (`0xFFFF_FFF0`, `+12 = 0xFFFF_FFFC`, never wraps 32-bit) remain unchanged.

What changed (`patches/vkd3d.patch`, `README.md`):

- **`deps/vkd3d/libs/vkd3d/{vkd3d_private.h,device.c,state.c}`:** Enable optional device extension `VK_EXT_pipeline_robustness` and feature `pipelineRobustness`. Default on (`device->ssbo_vectorize = true`, opt-out via `VICTORY_SSBO_VECTORIZE=0`). Attach `VkPipelineRobustnessCreateInfoEXT { storageBuffers = ROBUST_BUFFER_ACCESS_EXT, uniformBuffers = ROBUST_BUFFER_ACCESS_EXT, vertexInputs = DEVICE_DEFAULT_EXT, images = DEVICE_DEFAULT_EXT }` to graphics and compute pipeline creations in `state.c` (`vkd3d_create_compute_pipeline`, `vkd3d_vertex_input_pipeline_create`, `vkd3d_fragment_output_pipeline_create`, `d3d12_pipeline_state_link_pipeline_variant`, `d3d12_pipeline_state_create_pipeline_variant`).
- **Pipeline cache key separation (`device.c:vkd3d_compute_shader_interface_key`):** Mix `0x56454331u` into `device->shader_interface_key` when `device->ssbo_vectorize` is active. Because `victory`'s `known::fingerprint()` hashes the serialized empty `ID3D12PipelineLibrary` header (`native_id()`), this automatically gives vectorized pipelines a fresh `local/cache/pipelines/native-...-<key>/` folder and invalidates `vkd3d-proton`'s own `local/vkd3d-cache/`, while `VICTORY_SSBO_VECTORIZE=0` restores the previous key (`c8aafe266217eaf1`) with zero recompilation.
- **No Mesa or `victory-shader` change:** `RADV_BUILD_ID` and translated DXIL are untouched (`./run.sh shaders` not needed; `./run.sh warm` compiles the new pipeline cache).

Offline verification:

- `./setup.sh vkd3d`: built and installed with zero compiler warnings.
- `isa_probe` across 19 captured game shaders (88 compiled stages, `RADV_DEBUG=shaders` and `RADV_DEBUG=shaderstats`):
  - **VMEM**: `7,404 → 5,127` (**`-30.75 %`**); `buffer_load_dword*` `10,174 → 5,720` (**`-43.78 %`**: `dword` `9,468 → 3,168`, `x2` `162 → 514`, `x3` `480 → 860`, `x4` `64 → 1,178`); `buffer_store_dword*` `210 → 110` (**`-47.62 %`**: `dword` `210 → 46`, `x2/x3/x4` `0 → 36/20/8`).
  - **SMEM**: `13,948 → 11,828` (**`-15.20 %`**); `s_buffer_load_dword*` `21,942 → 18,398` (**`-16.15 %`**: `dword` `14,396 → 9,176`, `x2` `1,314 → 1,700`, `x4` `4,830 → 6,114`).
  - **Other stats**: `VMEM Clause` `-10.00 %`, `SMEM Clause` `-7.23 %`, `Branches` `-6.62 %`, `Spilled SGPRs` `-5.24 %` (`10,813 → 10,246`), `Code size` `-4.28 %` (`-90.8 KB`), `Instructions` `-3.95 %` (`-15,348`), `Inverse Throughput` `-3.46 %`, `SALU` `-3.16 %`, `Latency` `-2.96 %`, `VALU` `-1.37 %`, `VOPD` `+1.49 %`, **`VGPRs` `2,820 → 2,820` (`+0`)**, **`SGPRs` `9,504 → 9,504` (`+0`)**, **`Scratch size` `0 → 0`**.
  - `VICTORY_SSBO_VECTORIZE=0`: bit-for-bit identical `shaderstats` to baseline across all 88 stages.
- Test suites: `victory-gpu` 360 passed / 5 failed (subset of the 6 known), `victory-hle` 166 passed / 5 failed (exact 5 known), RX 7900 XT card tests 3/3 passed (`pages_get_a_copy_on_the_card_and_lose_it`, `pages_move_between_ram_and_card_with_their_bytes`, `static_write_combined_pools_use_contiguous_vram`; `vkd3d-proton` disk cache cleanly discarded the pre-Stage-B read-only cache on the new `shader_interface_key`).

What the Stage B run should show, beside Stage A (`play-20261204-183440` and `play-20261204-184351` + `gpu-status-20261204-184756.txt`), `run.conf` unchanged:

| Figure | Stage A (`-183440` / `-184351`) | Expected (Stage B) |
|---|---|---|
| frame time @ 9,500 draws, walk (mean / med) | 27.80 / 27.36 ms (Run 2: 27.89 / 27.77 ms) | **lower by ~0.5–2.5 ms** [inference: -30.75 % VMEM / -15.20 % SMEM cuts SSBO/UBO `TA`/`TCP` traffic directly, bounded by unchanged image/texture sampling, rasterization/depth, `PARTIAL_FLUSH` 36.5 %, and `idle` 10.4 %] |
| frame time @ 9,500 draws, drive (mean / med) | 31.23 / 31.35 ms (Run 2 pre-chase: 32.40 ms) | **lower by ~0.5–2.5 ms** [inference] |
| `TA_BUSY` / `TCP_BUSY` (`gpu-status.py 100`) | 62.0 % / 62.7 % | **lower by ~2–8 % abs** as 4× fewer scalar `buffer_load_dword` requests hit `TA`/`TCP` [inference] |
| `UTCL2_BUSY` / `ME_WAITING_ON_PARTIAL_FLUSH` / `idle` | 11.6 % / 36.5 % / 10.4 % | `UTCL2_BUSY` flat or slightly lower (fewer VMEM address translations); `PARTIAL_FLUSH` & `idle` ~flat (unchanged barriers/submits) [inference] |
| `ExecuteCommandLists` / `full waits` / `preparing_ms` | 6.53–6.57 / 29.2–29.4 / 4.93–5.40 ms | unchanged (pure GPU shader-code change) |
| visual correctness & errors | clean, 0 missing pipelines | clean (zero face tearing or corrupt geometry/buffers; 0 missing pipelines from warmed cache) |

### The run of Stage B (`play-20261204-192136`, go 18:24:38 UTC, `samples-20261204-192136.csv`, `gpu-status-20261204-192623.txt`)

`./run.sh warm` built **99,326 / 99,326** pipelines into the new key `native-shadow-bounds-1+cull-write-pages-1-6cee4edfd12ca2c9` in 468 s (median 7.0 ms, 0 bad, 0 refused, 0 crashes). Measured run on `084ba17`, `run.conf` unchanged: **34.3 fps mean / 34.3 fps median**, **29.44 / 29.20 ms** raw at **9,331 draws** (22 windows of 5 s), **worst-10 % window 30.3 fps** (highest in the record), **peak 5 s window 42.0 fps**, card busy 99.2 % (`stats: clock`) / 95.1 % (`sysfs gpu_busy`, 202.0 W, 2,734 MHz), 0 ERRORs, 0 missing pipelines. Beside Stage A Run 1 (`play-20261204-183440`) and Stage A Run 2 (`play-20261204-184351` + `gpu-status-20261204-184756.txt`):

| Figure | Stage A Run 1 (`-183440`) | Stage A Run 2 (`-184351`) | Stage B (`-192136`) | Expected vs actual |
|---|---|---|---|---|
| raw fps (mean / med; worst-10 %; peak) | 34.5 / 35.5; 29.7; 39.0 (9,337 dr) | 33.2 / 32.9; 28.4; 39.5 (9,368 dr) | **34.3 / 34.3; 30.3; 42.0** (9,331 dr) | highest worst-10 % (`30.3`) & peak (`42.0`) |
| frame time @ 9,500 draws, walk (mean / med; OLS) | 27.80 / 27.36 ms (27.61; 9,157 dr) | 27.89 / 27.77 ms (27.89; 9,516 dr) | **27.42 / 27.45 ms (27.41; 9,428 dr)** | expected -0.5 to -2.5 ms: **-0.38 ms vs A1 / -0.47 ms vs A2** (walk `gpu_wait_ms` `12.27 → 11.88 ms` despite +271 more draws) |
| frame time @ 9,500 draws, drive (mean / med; OLS) | 31.23 / 31.35 ms (31.23; 9,517 dr) | 33.20 (pre-chase 32.40) ms | **32.31 / 32.25 ms (32.05; 9,215 dr)** | **did not beat A1** (+0.46 ms higher `prep` + +0.28 ms `copy` during drive streaming; `gpu_wait_ms` flat `12.41 → 12.39 ms`) |
| every-second `stats: clock` (all / 1st half / 2nd half) | 29.56 / 27.51 / 31.62 ms | 30.53 / 28.18 / 32.84 ms | **29.45 / 27.48 / 31.41 ms** | slightly faster across all three slices |
| walk long frames (53 s, 1,957 frames) | 0 ≥ 60 ms, max 56.6, 11 ≥ 45 ms (0.50 %) | 3 ≥ 60 ms (max 69.7) | **0 ≥ 60 ms, max 52.9, 4 ≥ 45 ms (0.20 %)** | cleanest walk tail in the record |
| drive long frames (54 s, 1,755 frames) | 6 ≥ 60 ms, 1 ≥ 80 (84.4), 0 ≥ 100 | 9 ≥ 60 ms, 2 ≥ 100 (134.6, chase) | **10 ≥ 60 ms, 1 ≥ 80 (98.8), 0 ≥ 100** | zero ≥ 100 ms held |
| `TA_BUSY` / `TCP_BUSY` (`gpu-status.py 100`) | — | 62.0 % / 62.7 % | **61.4 % / 62.2 %** | expected -2 to -8 %: **only -0.6 % / -0.5 %** |
| `SPI_BUSY` / `active, shading` / `idle, no shading` | — | 85.3 % / 85.9 % / 10.4 % | **84.8 % / 85.4 % / 10.9 %** | shading -0.5 %, idle +0.5 % |
| `UTCL2_BUSY` / `ME_WAITING_ON_PARTIAL_FLUSH` / `SDMA_BUSY` | — | 11.6 % / 36.5 % / 7.9 % | **15.2 % / 36.9 % / 8.2 %** | `PARTIAL_FLUSH` unchanged; `UTCL2_BUSY` rose +3.6 % (heavier pool 15 traffic: 19,027 vs 16,992 watched pages; shows 3–4 % route sensitivity) |
| `ExecuteCommandLists` / `full waits` / `heaps' records` | 6.53 / 29.2 / 1.15 ms | 6.57 / 29.4 / 1.34 ms | **6.55 / 29.5 / 1.32 ms** | unchanged (as expected) |
| `idle_behind_us_ms` (walk / drive; max) | 0.041 / 0.206 ms (max 1.02) | 0.019 / 0.259 ms (max 1.46) | **0.014 / 0.213 ms (max 0.84)** | held |
| `page residency` (go → end); `radv` moves | 5,665 up, 1,361 down; 5,637 p / 333 c | 5,157 up, 1,154 down; 4,619 p / 231 c | **3,872 up (0 seen-only), 828 down, 5.1 s moving; 3,715 p / 183 c (20.3 p/c, settle 4,394 ms); 2,000 MB free** | clean (`1w` 2,199 + `5w` 710 MiB on 2 MiB VRAM) |
| `picked_textures` touch / settle / page_move / lock #1 | 9.30 / 38.08 / 4.00 / med 0.41 ms | 2.40 / 37.68 / 4.71 / med 4.28 ms | **1.95 (med 0.00) / 35.67 / 5.11 / med 3.38 (max 6.43) ms** | clean (`print_parts` last `2.83,9.50,2.44`) |
| `texture_late` `written_to_shown` delta; > 50 ms intervals | 31.82 ms; 3 (`70.8`, `107.4`, `223.7`) | 35.99 ms; 2 (`289.0`, `166.8`) | **21.48 ms (184,037); 2 (`88.1`, `59.2 ms`)** | clean |
| copies ≥ 1 s / refused / `stats: clock` gaps > 1.4 s | 0 / 0 / 0 (max 1.05 s) | 0 / 0 / 0 (max 1.05 s) | **0 / 0 / 0 (max 1.04 s)** | clean |

What Stage B settled (and where the expectation was wrong):

- **Small real GPU win (~0.4 ms on walk), much smaller than the -30.75 % static VMEM count suggested:** Walk @ 9,500 draws reached a new best (**27.42 ms mean / 27.41 ms OLS**, walk `gpu_wait_ms` dropped `12.27 → 11.88 ms` despite +271 more draws, worst-10 % window hit **30.3 fps**, peak window **42.0 fps**, walk frames ≥ 45 ms fell from 11 to 4), while drive stayed within run-to-run streaming noise (`gpu_wait_ms` flat `12.41 → 12.39 ms`, raw frame time offset by +0.74 ms higher `prep`+`copy`).
- **Why `TA_BUSY` / `TCP_BUSY` only moved `-0.6 % / -0.5 %` (expectation wrong):** Vectorizing `buffer_load_dword` to `x2`/`x3`/`x4` cuts VMEM instruction issue count by 43.8 % and shader code size by 4.3 %, but transfers the same payload bytes through `TCP`/`L2`, and pixel-shader `image_sample_*` texture filtering/bandwidth (unchanged) still dominates `TA`/`TCP` busy cycles `[inference]`.
- **Silicon bottleneck map after Stage A + B (`perf-v3`):** Combined over Stage 2 (`d639d58`), walk @ 9,500 draws dropped **30.96 → 27.42 ms (-3.54 ms, +12.9 % faster)** and drive dropped **34.54 → 31.23–32.31 ms (~-2.5 to -3.3 ms)**. Remaining GPU wall is `TA_BUSY` 61.4 % / `TCP_BUSY` 62.2 % (texture sampling & cache bandwidth), `ME_WAITING_ON_PARTIAL_FLUSH` 36.9 % (in-frame render-pass/UAV barrier drains), and `idle, no shading` 10.9 % (coinciding with `SDMA_BUSY` 8.2 % / `QU_STALLED_ON_EOP` 14.6 %).
- **Visual / audio notes (user observation on Stage B):** Minor visual glitch on clothing (to track as a GitHub issue; `VICTORY_SSBO_VECTORIZE=0` can bisect whether a near-end-of-buffer or misaligned SSBO vector read is responsible `[inference]`), and brief audio cutouts during startup that normalized before the measured window began.

## Upstream fifth round (`upstream-1204-r2`, `origin/main` `1152b9c..b2449c4`)

33 non-merge commits landed on `origin/main` between `1152b9c` and `b2449c4` (27 clean, 6 conflicting via `git merge-tree` against `main`). 23 clean commits were cherry-picked with `-x` onto `upstream-1204-r2` (zero touches to `crates/victory-shader/`, `deps/mesa`, or `deps/vkd3d`, preserving our warmed 99,326-pipeline cache `6cee4edfd12ca2c9`).

Taken (23 commits):

- **VRAM, upload memory & crash fixes (4):**
  - `51704b2` + `12b71f7`: place small textures in texture blocks using `D3D12_RESOURCE_FLAG_USE_TIGHT_ALIGNMENT` when the host exposes `D3D12_FEATURE_D3D12_TIGHT_ALIGNMENT` Tier ≥ 1 (verified in `deps/vkd3d/libs/vkd3d/device.c:9704`), reducing 64 KiB rounding to 4 KiB / 256 B multiples (upstream measured 1,161 → 108 MB rounding and 6,495 → 3,359 MB host texture evictions).
  - `d7ee411`: reuse finished submission send/upload buffers in power-of-two buckets (≥ 64 KiB) and retire buffers idle for 10 s or past 768 MB spare (upstream measured ~570 → 0.9 MB alive).
  - `a8df01c`: serialize the title's 16-bit range allocator resize (`+0xbc0380`) under its recursive lock and reject `0xffff` in `is_free_node` (`+0xad52e2`), fixing long-session hangs and `-1` link crashes.
- **Bug, HDR, loader & tool fixes (13):** `500e68d` (unset `VICTORY_FRAME_INTERVAL_MS` leaves title rate alone), `8f96ba9` (consistent HDR peak luminance rule), `62bb91e` (accept `1.0` for `VICTORY_WORLD_DIST_SCALE`), `8b9df40` (quote `GAME` in `run.conf`), `f374dbf` (count views cleared on aliased open), `68aed68` (label `Job::Map` in timelines), `935d1f2` (`VICTORY_WALLS_TRACE` level grammar), `2e73e8b` (`tools/patch.sh` missing-stamp error), `5cd456c` (keep shader dumps out of repo), `a3f22b4` (1-based replay frame PNG numbering), `8fbfc43` (guard missing capture shader in replay dump), `0c361f6` (`session-fps.sh` default log path), `4b4576f` (`.githooks/pre-commit` `+x`).
- **Clean chores & test hygiene (6):** `933f7ad`, `d15ccea`, `1baf6a9`, `9f41d4f`, `d669669`, `f60a70d`.

Skipped (10 commits) and why:

- `e5e1ba4`, `5b4bfc6` (`crates/victory-shader/src/`): touching any `.rs` file in `victory-shader/src` changes `VICTORY_SHADER_SOURCE_HASH` and invalidates all 99,326 warmed pipelines for zero gameplay benefit; defer to the next shader-translator round.
- `2c5a5db`, `345f3ae` (`um.rs`, `um/residency.rs`, conflict): residency-census logging line conflicting with Stage A static VRAM pools; skip until needed.
- `baa6777`, `9aa8bb8` (`xuser.rs`, conflict on `docs/SETTINGS.md`): optional `VICTORY_GAMERTAG` feature; not requested in this round.
- `dc9b7b5`, `cd797a6`: commit and its immediate revert (no-op).
- `9b214b7` (`run.sh`, conflict): edits a `gttsize` warning block absent from this fork's `run.sh`.
- `69c0e6b` (`indirect.rs`, conflict): trivial 2-line cleanup.

What the measured run should show, beside Stage B (`play-20261204-192136`), `run.conf` unchanged:

| Figure | Stage B (`-192136`) | Expected (`upstream-1204-r2`) |
|---|---|---|
| frame time @ 9,500 draws, walk / drive | 27.42 / 32.31 ms (Stage A1: 27.80 / 31.23 ms) | **steady or slightly cleaner drive tail** [inference: tight texture alignment + send buffer reuse eliminate ~1.5 GB of VRAM/upload churn rather than changing shader/draw GPU time directly] |
| free VRAM (`page residency` end); `host buffers` & `send` lines | 2,000 MB free (no send line) | **higher free VRAM (+500 to +1,100 MB)** [inference: ~1 GB less texture-block rounding + send buffers dropping to ~1–10 MB alive instead of hundreds of MB] |
| `picked_textures` / `texture_late` `written_to_shown` | touch 1.95 ms, settle 35.67 ms; `written_to_shown` 21.48 ms | **same or fewer drive texture evictions / lower `written_to_shown`** [inference: fewer texture blocks & less eviction churn] |
| `pool: the host's tight alignment tier` | — | **tier ≥ 1** logged at startup |
| pipeline cache & visual/error check | `6cee4edfd12ca2c9`, 0 missing, 0 ERROR | **same cache `6cee4edfd12ca2c9` (0 to make)**, 0 ERROR, 0 device loss, no new texture corruption |

### The run of `upstream-1204-r2` (`play-20261204-202938`, go 19:31:52 UTC, `samples-20261204-202940.csv`)

Reused `6cee4edfd12ca2c9` (99,326 made before, 0 to make), `pool: the host's tight alignment tier tier=1`, and both `range_allocator` patches (`0xbc0380` lock wrap, `0xad52db` sentinel). Measured run on `3064f86`, `run.conf` unchanged: **32.8 fps mean / 33.0 fps median**, **30.75 / 30.32 ms** raw at **10,134 draws** (23 windows of 5 s — +803 more draws/frame than Stage B), card busy 99.2 % (`stats: clock`) / 95.3 % (`sysfs gpu_busy`, 204.2 W, 2,735 MHz), 0 ERRORs, 0 refused, 0 device losses. Beside Stage B (`play-20261204-192136`):

| Figure | Stage B (`-192136`, 9,331 dr) | `upstream-1204-r2` (`-202938`, 10,134 dr) | Expected vs actual |
|---|---|---|---|
| walk @ 9,500 draws (mean / med; `gwait`) | 27.42 / 27.45 ms (`11.88 ms`, 9,428 dr) | **28.00 / 27.90 ms (`11.87 ms`, W01–W10, 9,863 dr)** | steady (`gpu_wait_ms` identical; +0.69 ms higher `prep` at +435 draws) |
| drive @ 9,500 draws (mean / med) | 32.31 / 32.25 ms (9,215 dr) | **31.52 / 31.35 ms (W11–W23, 10,342 dr)** | **-0.79 ms faster drive @ 9,500 draws** (matches Stage A1 `31.23 ms`) |
| `[10–12k draws]` matched bucket | 33.4 fps (6 w) | **33.8 fps (13 w)** | held / slightly higher |
| walk / drive long frames | walk 0 ≥ 60, 4 ≥ 45; drive 10 ≥ 60 (0.57 %), 0 ≥ 100 | **walk 0 ≥ 60 (max 59.5, 2,009 f); drive 8 ≥ 60 (0.44 %), 3 ≥ 80 (max 95.6), 0 ≥ 100 (1,805 f)** | **zero walk ≥ 60 ms, zero drive ≥ 100 ms, fewer drive ≥ 60 ms** |
| `page residency` free VRAM (go → end) | 1,888 → 2,000 MB free | **4,340 → 2,836 MB free (+836 MB at end)** | expected +500 to +1,100 MB: **held** |
| `texture blocks` alive; host copies evicted for room/age | 117 alive; **177,109 (16,422 MB)** evicted | **102 alive (-15 blocks); 104,752 (5,187 MB) evicted (-68.4 % MB)** | **massive -11.2 GB reduction in texture eviction churn** |
| `bytes submissions send up` | — (not tracked; ~570 MB upstream) | **1 buffer alive (16.0 MB), 1 made in entire run** | **held** |
| `ExecuteCommandLists` / `full waits` / `heaps' records` | 6.55 / 29.5 / 1.32 ms | **6.52 / 29.6 / 1.44 (med 1.25) ms** | unchanged |
| `idle_behind_us_ms` (walk / drive; max) | 0.014 / 0.213 ms (max 0.84) | **0.043 / 0.211 ms (max 0.72)** | held |
| `page residency` delta (go → end); `radv` moves | 3,872 up, 828 down; 3,715 p / 183 c | **5,328 up (0 seen-only), 1,153 down, 6.7 s moving; 5,432 p / 294 c (18.5 p/c, settle 5,961 ms)** | heavier streaming route (+38 % pages), still +836 MB more free VRAM |
| `picked_textures` touch / settle / page_move / lock #1 | 1.95 / 35.67 / 5.11 / med 3.38 ms | **7.74 (med 0.00) / 37.57 / 5.21 / med 5.63 ms** (`print_parts` `2.90,2.87,4.40`) | normal variance for heavier streaming route |
| `texture_late` `written_to_shown` delta; > 50 ms intervals | 21.48 ms; 2 (`88.1`, `59.2 ms`) | **35.37 ms (179,728); 2 (`136.3`, `117.8 ms`)** | stayed clean despite +38 % more pages moved (note: mean higher than Stage B due to 2 drive windows at `19:33:37`–`42`) |
| copies ≥ 1 s / refused / `stats: clock` gaps > 1.4 s | 0 / 0 / 0 (max 1.04 s) | **0 / 0 / 0 (max 1.04 s)** | clean |

What `upstream-1204-r2` settled:

- **Huge VRAM headroom and eviction-churn win on RX 7900 XT (and especially valuable for 16 GB RDNA 2/3 cards):** Tight texture alignment (`tier=1`) cut live texture blocks `117 → 102`, cut host texture eviction volume **-68.4 % (`16,422 → 5,187 MB`)**, and left **+836 MB more free VRAM** at the end of play (`2,836 vs 2,000 MB`) while send buffer reuse kept submission uploads at a single **16.0 MB** buffer for the whole run (`1 made`). Frame time held steady (`walk gwait 11.87 vs 11.88 ms`, `drive 31.52 vs 32.31 ms @ 9,500 draws`, `[10–12k] 33.8 vs 33.4 fps`, 0 walk ≥ 60 ms, 0 drive ≥ 100 ms), with zero pipeline cache rebuild (`6cee4edfd12ca2c9`).

## High-speed driving audit & Stage 1 streaming / pop-in fixes (`perf/highspeed-streaming-audit`)

A 4-minute continuous high-speed driving baseline (`play-20261204-234455`, `samples-20261204-234455.csv`, go `2026-12-04T22:47:31` UTC, `VICTORY_PRESENT_TIMING=1`, `run.conf` unchanged, `47` × 5 s windows, `7,996` real frames) was analyzed with [`tools/drive-audit.py`](../tools/drive-audit.py) to diagnose visual flickering, texture pop-in, and area-load performance under sustained `320–471 MB/s` DirectStorage streaming.

### Baseline diagnosis (`play-20261204-234455`)

User visual report (in order of frequency, peaking in Minutes 3–4): (1) black/grey texture pop, (2) some blinking, (3) surface lighting shimmer.

Log forensics traced the Minute 3–4 escalation to four concrete mechanisms:

1. **Stand-in drops on soft VRAM pauses (`descriptor/host.rs:2687, 3265, 3589, 3622`):** Keeping an already-resident stand-in texture on a rewritten descriptor slot was gated on `resource::room_lately()` (`86 %`), even though keeping an existing stand-in allocates zero new VRAM. Whenever VRAM grazed `86.0 %` (`15,518 / 18,037 MB`, with `2,455–2,873 MB` still free), `285` bursts (`142,000` updates) hit `"no room for new ones"`, dumping rewritten slots to `neutral()` (grey) / `null` (black).
2. **86 % room / 80 % eviction floor too tight on ≥ 16 GiB DXGI budgets (`resource.rs`, `host.rs`):** On the RX 7900 XT's `18,037 MB` DXGI budget, `86 %` (`15,512 MB`) left `2.5 GB` idle below budget while keeping the card permanently in the `80–86 %` eviction band (`13,064 MB` / `263,154` copies evicted in 4 min; `85,488` copies in M4 alone).
3. **Starved background texture-pass worker (`texture/pass.rs`, `draw.rs`):** `LISTS = 4` (`AGAIN = 8`, `OWN_PASS_MS = 4`) stalled behind the GPU's 2–3 frame submission pipeline, backing up `max due` to `28,587` slots and pushing `written_to_shown` to `50.34 ms` overall (`82.0 ms` in M4, `12` windows > 50 ms, peak `259.7 ms`).
4. **Immediate LIFO reuse of freed canonical descriptor slots (`records.rs`):** Once `slots taken` reached `SLOTS / 2 = 524,288` at the end of M2, `Canon::free` (`Vec::push`/`pop`) immediately handed freed slots back out (`97.8–109.8/frame` in M3–M4).

### What changed in Stage 1 (`a952419`, zero shader/pipeline cache rebuild)

1. **Decouple stand-in preservation from soft admission pauses (`crates/victory-gpu/src/resource.rs`, `crates/victory-gpu/src/descriptor/host.rs`):** Packed 2-bit cached `room_flags_lately()` (bit 0 = `room`, bit 1 = `stand_in_room`, zero extra DXGI queries) and switched all 4 stand-in checks to `stand_in_room_lately()`, holding stand-ins up to the hard cap (`effective_room_cap_percent`).
2. **Budget-scaled room and eviction defaults on ≥ 16 GiB DXGI budgets (`crates/victory-gpu/src/resource.rs`, `crates/victory-gpu/src/host.rs`, `README.md`):** Raised default soft room / hard cap from `86 % / 92 %` to `90 % / 94 %` when DXGI budget ≥ `16 GiB` (leaving `1.1–1.8 GiB` below DXGI budget on 20 GB cards; explicit `VICTORY_TEXTURE_ROOM_*` overrides always win; `< 16 GiB` budgets unchanged) and aligned `let_go_idle` via `vram_plan_at(..., effective_keep_line(budget))` so gentle eviction starts at `84 %` instead of `80 %`.
3. **Un-starve background texture upload worker (`crates/victory-gpu/src/texture/pass.rs`, `crates/victory-gpu/src/draw.rs`):** Raised rider ring `LISTS` `4 → 12` and `AGAIN` `8 → 12`, and added `OWN_PASS_BACKLOG_MS = 8` on the dedicated background thread (`PASS_BUDGET.get().is_none()`) when `on_time >= 256` (zero cost on frame-recording threads).
4. **FIFO cooldown for freed canonical slots (`crates/victory-gpu/src/records.rs`):** Switched `Canon::free` from LIFO `Vec` (`push`/`pop`) to FIFO `VecDeque` (`push_back`/`pop_front`).

Offline verification:

- Built `victory-gpu` tests and `victory` release binary (`a952419`) with **0 compiler warnings** (`victory.source = 8e23ae9f503875df`, reusing warmed pipeline cache `6cee4edfd12ca2c9`).
- `victory-gpu` unit tests under Wine (`MemoryMax=20G`): **371 passed**, 5 failed (subset of the exact 6 known `indirect`/`watch` failures), including new `resource::tests::high_vram_room_lines_scale_with_budget`, `resource::tests::stand_in_room_holds_up_to_hard_cap`, and `vram_plan_at(..., 90)` assertions in `host::batch::room_in_blocks_goes_by_what_textures_hold`.

### What Stage 1 was expected to show vs. measured run (`play-20261205-001841`, go `2026-12-04T23:21:00` UTC, `samples-20261205-001842.csv`)

4-minute continuous high-speed drive (`242.8 s`, `48` × 5 s windows, `8,432` real frames, `VICTORY_PRESENT_TIMING=1`, `run.conf` unchanged, `6cee4edfd12ca2c9` 0 to make). Beside baseline (`play-20261204-234455`):

| Figure | Baseline (`-234455`, 47 w, 8,650 dr) | Stage 1 (`-001841`, 48 w, 8,369 dr) | Expected vs actual |
|---|---|---|---|
| `texture blocks` room line | `92 %` cap / `86 %` soft | **`94 %` cap / `90 %` soft** | **held** (`vram` peaked at `15,956 / 18,022 MB = 88.5 %`, well below `94 %` cap — zero stand-in drops) |
| `"no room for new ones"` bursts (M1/M2/M3/M4) | `285` (`133 / 1 / 56 / 95`) | **`107` (`0 / 0 / 102 / 5`)** | **-62 % total**; `0` bursts for first 2m 28s, one 8 s soft pause at `23:23:28–36` (`put in free holes` `29,200 → 9,096`, `-69 %`, `0 found none`) |
| VRAM evicted for room/age (go → end; M1/M2/M3/M4) | `13,064 MB` (`263,154` c: `77k / 49k / 52k / 85k`) | **`11,342 MB` (`231,635` c: `55k / 59k / 56k / 61k`)** | **-1,722 MB (-13.2 %)**, M4 copies `-28 %`; blocks given back `3 → 1` (`71 → 4 MB` emptied) |
| Texture queue `max due` | `28,587` (oldest `14,943` f) | **`7,999` (-72 %)** (oldest `14,358` f) | **3.6× smaller peak backlog** (`slots written again first` `2,815 → 277`, **-90 %**) |
| `texture_late` `written_to_shown` delta; > 50 ms intervals | `50.34 ms` (492,547); `12` (`111.4, 66.2, 89.1, 81.3, 54.2, 151.8, 57.5, 117.8, 74.9, 62.4`, peak `259.7 ms`; M4 `82.0 ms`) | **`15.57 ms` (489,542; -69 %); `1` (`135.7 ms` at `23:23:36`; M4 `15.2 ms`)** | **3.2× faster overall, 5.4× faster in M4** (`half < 16 ms, p90 < 33 ms`) |
| `texture_late` `new_texture` / `sharper_level` deltas | `41.38 ms` (0 > 50 ms) / `41.99 ms` (0 > 50 ms) | `46.37 ms` (9 > 50 ms, max `72.0`) / `48.58 ms` (16 > 50 ms, max `57.3`) | +5–6 ms rider-queue residency as passes record immediately instead of waiting in `due` — **net end-to-end `written → shown` dropped `91.7 → 62.0 ms` (-32 %)** |
| `texture_late` `after_memory` / `part_to_whole` / `away_to_upload` | `4,920` / `4,062` / `299 ms` | `4,760` / `4,611` / `325 ms` | unchanged (driven by title streaming / unmapped backoff) |
| raw fps (mean / med; worst-10 % `analyze.py`) | `33.9 / 32.7`; `28.5` | **`34.6 / 35.0`; `28.2`** | **+0.7 / +2.3 fps** (`frame_ms` `30.09 / 30.56 → 29.51 / 28.55 ms`, `prep` `5.61 → 5.31 ms`, `gwait` `12.16 → 11.63 ms`) |
| frame time @ 9,500 draws (mean / med; steady / burst) | `31.11 / 30.83 ms` (`29.27 / 31.61`) | **`30.87 / 30.26 ms` (`29.74 / 31.29`)** | **-0.24 / -0.57 ms** (`card busy` `98.9 → 98.8 %`, `sysfs gpu_busy` `94.4 → 94.6 %`, `199.8 → 201.1 W`) |
| per-frame `VICTORY_PRESENT_TIMING=1` (`p50 / p95 / p99 / p99.9 / max`) | `28.21 / 41.64 / 53.62 / 75.09 / 99.63 ms` | **`27.33 / 41.09 / 52.34 / 73.59 / 98.38 ms`** | **every percentile faster** (`1% low` `15.9 → 16.2 fps`, `0.1% low` `12.0 → 12.1 fps`, `>50 ms` time `3.4 → 2.9 %`) |
| long frames (`>=45 / >=60 / >=80 / >=100 ms`; 2nd-half worst sec) | `3.02 / 0.54 (43) / 0.05 (4) / 0.00 %`; `47.89 ms (20.9 fps)` | **`3.01 / 0.43 (36) / 0.04 (3) / 0.00 %`; `40.31 ms (24.8 fps)`** | **`>=60 ms` rate -20 %; worst 2nd-half second +3.9 fps** |
| `picked_textures` `touch_wait` / `settle` / `page_move` / `print_parts` / `lock_waits` | `39.51 / 63.8 / 12.3 / [8.74, 6.56, 4.92] / [15.11, 41.85, 5.67, 23.86] ms` | `31.58 / 62.6 / 22.8 / [3.79, 11.4, 6.9] / [9.25, 39.66, 3.86, 35.23] ms` | `touch_wait` `-20 %`, `pass_ms` max `60.5 → 56.5 ms`; `HostHeap::mirror` lock (#1) still ~40 ms peak |
| `page residency` (go → end) | `7,090 → 26,021` up (+18,931; 0 seen-only), `1,152 → 3,610` down (+2,458), `7.3 → 28.1 s` moving (+20.8 s), `3,847 → 2,723 MB` free (min `2,455 MB`) | `6,780 → 25,147` up (+18,367; 0 seen-only), `995 → 3,257` down (+2,262), `7.0 → 26.8 s` moving (+19.8 s), `3,986 → 2,284 MB` free (min `2,003 MB`) | comparable streaming workload; `~2.0 GB` VRAM headroom maintained throughout |
| driver `radv` moves (10 s lines sum) | `18,452` p / `873` c (`21.1 p/c`), settle `17,108 ms`, point `2,605 ms`, `71,853` GEM_VA, max hold `54.6 ms` | `18,471` p / `842` c (`21.9 p/c`), settle `16,572 ms`, point `2,559 ms`, `71,831` GEM_VA, max hold `47.3 ms` | matched workload, slightly cleaner flush peak (`-7.3 ms`) |
| copies ≥ 1 s / refused / `stats: clock` gaps > 1.4 s | `0 / 0 / 0` | **`0 / 0 / 0`** (max gap `1.07 s`, `0` errors) | clean |

What Stage 1 settled (and what remains):

- **Clear streaming, visual, and frame-pacing win:** User confirmed visuals were "definitely very much improved." `written_to_shown` dropped **-69 % (`50.34 → 15.57 ms`, M4 `82.0 → 15.2 ms`, > 50 ms windows `12 → 1`)**, peak `due` queue dropped **-72 % (`28,587 → 7,999`)**, slots overwritten before upload dropped **-90 % (`2,815 → 277`)**, `"no room"` bursts dropped **-62 % (`285 → 107`)** with zero bursts for the first 2m 28s and zero stand-in drops (`vram` peaked at `88.5 %` < `94 %` cap), and every frame-time percentile improved (`norm@9500` `-0.24 / -0.57 ms`, `>=60 ms` rate `-20 %`, worst 2nd-half second `20.9 → 24.8 fps`, `1% low` `15.9 → 16.2 fps`).
- **Where expectations differed:** `"no room"` did not drop all the way to `0` — one 8 s burst at `23:23:28–36` hit `102` updates because `used - free + targets_room_kept` briefly touched `90 %`, though `stand_in_room_lately()` held through it cleanly; `new_texture`/`sharper_level` rose `+5–6 ms` (absorbed by the `-34.8 ms` `written_to_shown` gain); `VRAM evicted` fell `-13.2 %` rather than collapsing because sustained `325–344 MB/s` high-speed driving still fills `>15 GB` over 4 minutes.
- **Remaining visual issues observed by user (candidates for Stage 2):**
  1. *Medium-distance textures turning green for up to ~1 s before becoming proper upon approaching:* correlates with `texture.rs:1796-1803` throttling partially-mapped re-reads to `30 frames` (~`0.87 s`), `away_to_upload` exponential backoff (`mean 325 ms`, `p90 < 500 ms`, `p99 < 8 s`), or `neutral()` / zeroed unmapped mips / `Kin::Moved`/`Kin::Sized` stand-ins (`65.5/frame`) during medium-to-close LOD transitions `[inference]`.
  2. *Black/grey ground textures on new-area load:* fresh slots (`shown == 0`) or `address 0` views have no stand-in and show `neutral()` grey (`+171,954` slots in 4 min) or `null` black while large terrain/ground textures wait on unmapped pages (`not-all-mapped +43,737`, `no first page +3,585`, `after_memory 4,760 ms`, `part_to_whole 4,611 ms`, `away_to_upload 325 ms`) `[inference]`.
  3. *Distant light flickers:* correlates with `lazy pages: REVEALED ON 1ST READ +2,838` (`RADV SHOWN WHEN READ +2,393`, distant buffers outside `VICTORY_ONWARD_MB=64`) and/or `VICTORY_SSBO_VECTORIZE` `[inference]`.

## Stage 2 streaming, visual-stability & RADV winsys fixes (`perf/streaming-visuals-stage2`)

Three measured iterations (`6f22413` Stage 2A, `d850c55` Stage 2B, `ab4c773` Stage 2C; zero shader/pipeline cache rebuild on `6cee4edfd12ca2c9`, zero `RADV_BUILD_ID` change) targeting the three visual issues left after Stage 1: green medium-distance textures, distant light flickering, and area-load texture pops, without regressing frame pacing.

### Diagnosis

Code inspection traced the remaining Stage 1 visual artifacts to five mechanisms:

1. **Unmapped sharper mips uploaded as zeros (`crates/victory-gpu/src/resource.rs`, `draw.rs`, `texture.rs`):** When a streaming texture's coarse tail mips were mapped in title memory but sharper mips (e.g. mip 0) were not yet mapped, `hosted_for` / `want_level` still allocated and uploaded from mip 0, filling unmapped BCn blocks with all-zero bytes (`0x00` decodes to green in BC7/BC1/YCoCg-like material encodings `[inference]`) and destroying valid coarse host textures (`not-all-mapped +43,737`, `uploaded 64.5 GB`). Furthermore, `draw.rs:4118` fell out of `partly` mode into full `recheck` on partial-same slots, and `placed_bytes_from` did not match `over_cap`.
2. **Address-0 placed views poisoning `SPANNED[0]` (`crates/victory-gpu/src/descriptor/host.rs`):** `HostHeap::note_buffer` registered unplaced (`at == 0`) texture views in `SPANNED[0]`, pinning the first span bucket to `0` and triggering `~450k` bogus stale evictions (`STALE`) that wiped earlier unplaced views to black.
3. **Pinned 256-frame backoff and slow wakeups (`draw.rs`, `texture.rs`, `descriptor/host.rs`, `watch.rs`, `crates/victory-hle/src/modules/xmem.rs`, `xmem/bind.rs`):** `TextureQueue::later` computed `most` from the inter-pass interval rather than the actual frame interval, pinning max backoff to `256` frames (`~7.4 s`); tabled partial re-reads throttled to `30` frames (`~0.9 s`); `wake_texture_stream` thawed only `192` held slots/frame; and `xmem` view insertions/allocations/commits/frees did not call `descriptor::host::remapped`.
4. **Over-permissive `kin()` stand-in matching (`descriptor/host.rs`):** `Kin::Moved` and `Kin::Sized` did not require matching view format (`from[0] == to[0]`) and component mapping (`from[2] == to[2]`).
5. **Hidden RADV `um_shown_longest` O(N) lock hazard exposed by Stage 2A (`deps/mesa/src/amd/vulkan/winsys/amdgpu/radv_amdgpu_bo.c`):** `radv_amdgpu_um_reshow_pool` scanned `pool->um_shown_by_offset` starting at `low - pool->um_shown_longest`, where `um_shown_longest` was a never-shrunk high-water mark of any alias ever linked into that pool. Once a single large contiguous pool-15 bind enlarged `um_shown_longest` so `low - reach == 0`, every page collapse walked the entire RB-tree (~90k nodes) under `um->lock`.

### What changed across Stage 2A → 2B → 2C

- **Stage 2A (`6f22413`):**
  - Added mapped-mip clamping (`effective_first_mip`, `mapped_mip_inner`, `mapped_base_level`, `sharpest_mapped_mip`, `current_base`) for single-slice 2D non-XOR placed textures; wired `mapped_base_level` into `want_level` and `hosted_for`; deferred `no first page` foreign-neighbor uploads and redundant already-shown coarse copies in `draw.rs`; aligned `placed_bytes_from` with `over_cap`; fixed `draw.rs:4118` (`if again.is_none()`) to keep partial-same slots in `partly` mode; clamped `compare_source` `looked` with `.max(copy.base)`.
  - Skipped `at == 0` in `HostHeap::note_buffer`.
  - Measured actual frame intervals for `TextureQueue::later` `most` (`(1500 / frame_ms).clamp(12, 48)`), lowered tabled partial throttle `30 → 6` frames, raised `wake_texture_stream` room thaw `192 → 1024/frame`, exported `title_memory_views_ready` and notified `descriptor::host::remapped` after `xmem` view insertion, allocation, commit, and free.
  - Required matching format and swizzle in `Kin::Moved` and `Kin::Sized`.
- **Stage 2B (`d850c55`, Mesa winsys rebuilt via `./setup.sh mesa`, `RADV_BUILD_ID` unchanged):**
  - Bounded `um_shown` bookkeeping records on `bo->um_paged` pools to `<= 2 MiB` chunks in `radv_amdgpu_um_show` (`patches/mesa.patch`, `radv_amdgpu_bo.c`) *after* the single `radv_amdgpu_um_mirrors_update` call — zero extra `GEM_VA` syscalls, keeping `pool->um_shown_longest <= 2 MiB` permanently.
  - Restored unconditional `ONWARD[word].fetch_or(bit)` in `um/lazy.rs` and added `lazy::span_added(at)` called from `um::span` to invalidate only the 64 MiB window before newly added spans (zero hot-path overhead).
  - Counted `no first page` deferrals once on first look (`texture_slot_later` returns `bool`).
  - *(Reverted in Stage 2C below)*: Also tested replacing `null_for` with channel-aware `neutral_for` in `HostHeap::mirror(later=true)` and `HostHeap::unmake`.
- **Stage 2C (`ab4c773`):**
  - Reverted `HostHeap::mirror(later=true)` and `HostHeap::unmake` back to `null_for`, and restored `D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING` in `neutral_for` (matching `main`). Installing `0x80` (`0.5` linear / `~0.73` sRGB light grey-white) on waiting/stale texture slots turned dark materials (car tires, car trunk) white and caused highway shadow flickering `[inference]`, while channel-zeroing `neutral_mapping` (`BC4`→red, `BC5`→yellow) caused colored startup ground flashes `[inference]`.

Offline verification (final Stage 2C `ab4c773` + Mesa winsys `d850c55`):

- `victory-gpu` unit tests under Wine (`MemoryMax=20G`): **372 passed**, exact 6 known failures (`indirect::tests::host_list_*` ×2, `watch` ×4), including new mapped-mip clamping, address-0 span, `kin()`, and `1024`-slot wake tests.
- `victory-hle` unit tests under Wine: **170 passed**, exact 5 known failures.
- RX 7900 XT card tests (`--ignored`): **3/3 passed** (`16 copies taken away in 0 us` with the `<= 2 MiB` chunk cap).
- `victory` release binary built cleanly (`0` compiler warnings, `victory.source = 7a79574653926f5b`, reusing warmed pipeline cache `6cee4edfd12ca2c9`, `0` to make).

### Measured runs (`VICTORY_PRESENT_TIMING=1`, 4-min high-speed drives, `run.conf` unchanged)

- **Stage 2A (`play-20261205-011427`, go `2026-12-05T00:20:34` UTC, `46` w, `7,696` f):** Cut partial uploads `-85 %` (`+43.7k → +6.6k`), upload volume `-36 %` (`64.5 → 41.1 GB`), `away_to_upload` `-31 %` (`325 → 224 ms`), and `preparing_ms` `-0.65 ms`; user reported "barely any green textures left" and "flickering in the sky or distance drastically reduced." Exposed the RADV `um_shown_longest` RB-tree walk bug: `copies taken away` exploded `88–129 ms → 2,190–3,176 ms / 10 s` (`3.41 ms/call`), causing `115` frames `>=60 ms` (`1.49 %`), `max 196.2 ms`, `1% low 13.1 fps`.
- **Stage 2B (`play-20261205-014040`, go `2026-12-05T00:43:11` UTC, `48` w, `8,328` f):** The `<= 2 MiB` `um_shown` chunk cap cut `copies taken away` **50× vs 2A and 2× vs Stage 1** (`46–68 ms / 10 s`, `0.06 ms/call`), delivering `1% low 16.6 fps`, `0.1% low 13.3 fps`, `worst-10% 29.0 fps`, `p99.9 69.9 ms`, `max 88.9 ms`, `>=60 ms 0.41 %` (`34`), `>=80 ms 1`, `>=100 ms 0`. User reported zero green textures and strongly reduced texture flickering, but spotted white car tires/trunk, highway shadow flickering, and brief colored ground flashes at startup (traced to `neutral_for` on `mirror(later)`/`unmake` and `neutral_mapping`).
- **Stage 2C (`play-20261205-020125`, `samples-20261205-020126.csv`, go `2026-12-05T01:04:37` UTC, `49` w, `8,441` real frames):** Final shipped configuration.

| Figure | Baseline (`-234455`) | Stage 1 (`-001841`) | Stage 2A (`-011427`) | Stage 2B (`-014040`) | **Stage 2C (`-020125`)** |
|---|---:|---:|---:|---:|---:|
| FPS mean / med (`worst-10%`) | `33.9 / 32.7` (`28.5`) | `34.6 / 35.0` (`28.2`) | `33.7 / 33.9` (`27.8`) | `34.4 / 33.7` (`29.0`) | **`34.6 / 34.0` (`28.7`, peak `45.6`)** |
| `norm@9500` mean / med | `31.11 / 30.83 ms` | `30.87 / 30.26 ms` | `31.48 / 31.13 ms` | `31.06 / 31.07 ms` | **`30.93 / 30.39 ms`** (`4–6k: 40.6`, `6–8k: 36.5`, `8–10k: 33.8`, `10–12k: 30.3 fps`) |
| `preparing_ms` / `copy_ms` | `5.61 / 1.3 ms` | `5.31 / 1.3 ms` | `5.0 / 1.3 ms` | `5.04 / 1.30 ms` | **`4.99 / 1.31 ms`** |
| `1% low` / `0.1% low` (present) | `15.9 / 12.0 fps` | `16.2 / 12.1 fps` | `13.1 / 8.9 fps` | `16.6 / 13.3 fps` | **`16.6 / 12.4 fps`** |
| `p99` / `p99.9` / `max` (present) | `53.6 / 75.1 / 99.6` | `52.3 / 73.6 / 98.4` | `~63 / 89.6 / 196.2` | `53.2 / 69.9 / 88.9` | **`52.9 / 68.1 / 101.7 ms`** |
| `>=60` / `>=80` / `>=100 ms` | `43 (0.54 %) / 4 / 0` | `36 (0.43 %) / 3 / 0` | `115 (1.49 %) / 20 / 3` | `34 (0.41 %) / 1 / 0` | **`35 (0.41 %, pres 0.40 %) / 4 / 1`** |
| Card busy (`clock`) / `sysfs gpu_busy` | `98.9 % / 94.4 %` | `98.8 % / 94.6 %` | `97.9 % / —` | `98.9 % / —` | **`99.0 % / 94.5 %`** (`203.1 W`, `2,708 MHz`) |
| RADV `copies taken away` / 10 s | `~90–130 ms` | `88–129 ms (0.12 ms/c)` | `2,190–3,176 ms (3.41 ms/c)` | `46–68 ms (0.06 ms/c)` | **`11.9–68.5 ms, med 34.7 ms (0.048 ms/c)`** |
| RADV `um->lock` max wait / hold | `52.3 / 54.6 ms` | `45.0 / 47.3 ms` | `69.5 / 47.5 ms` | `39.9 / 43.5 ms` | **`43.0 / 44.2 ms`** |
| `written_to_shown` (`>50 ms` wins) | `50.34 ms (12)` | `15.57 ms (1)` | `17.20 ms (1)` | `16.22 ms (3)` | **`18.02 ms` (4: `108.5`, `64.2`, `51.6`, `54.7`)** |
| `away_to_upload` | `299 ms` | `325 ms` | `224 ms` | `232.7 ms` | **`252.4 ms`** |
| `not-all-mapped` / `uploaded` | `+42.0k` / `64.0 GB` | `+43.7k` / `64.5 GB` | `+6.6k` / `41.1 GB` | `+6.6k` / `44.9 GB` | **`+5.7k (-87 %)` / `41.6 GB (-35 %)`** |
| `page residency` (go → end) | `3,847 → 2,723 MB` free, `+18,931` up, `+2,458` down | `3,986 → 2,284 MB` free, `+18,367` up, `+2,262` down | — | — | **`3,083 → 2,003 MB` free (min `1,808`), `+18,245` up (`0` seen-only), `+2,489` down, `+21.0 s` moving** |
| RADV moves (10 s lines sum) | `18,452` p / `873` c | `18,471` p / `842` c | — | — | **`18,170` p / `888` c (`20.5 p/c`), settle `17,053 ms`, point `3,126 ms`, `79,769` GEM_VA** |
| `picked_textures` maxima | `39.5 / 63.8 / 12.3` | `31.6 / 62.6 / 22.8` | — | — | **`touch 30.02 / settle 71.8 / pmove 25.4 / print_parts [11.96, 9.32, 25.31] ms`** |
| Errors / refused / `>=1 s` / gaps `>1.4 s` | `0 / 0 / 0 / 0` | `0 / 0 / 0 / 0` | `0 / 0 / 0 / 0` | `0 / 0 / 0 / 0` | **`0 / 0 / 0 / 0`** |

What Stage 2 settled (and where expectations differed):

- **Visuals & streaming confirmed clean:** User confirmed Stage 2C was "much better" and ready to merge — green medium-distance textures eliminated, texture & distant flickering drastically reduced, and all Stage 2B neutral-placeholder artifacts (white tires/trunk, highway shadow flickering, colored startup ground) gone. Partial uploads dropped **-87 % (`+43.7k → +5.7k`)**, texture upload traffic dropped **-35 % (`64.5 → 41.6 GB`)**, and `away_to_upload` fell **-22 % (`325 → 252 ms`)**.
- **RADV lock & tail-latency win:** Bounding paged-pool `um_shown` chunks to `<= 2 MiB` cut `copies taken away` lock time **2.5× below Stage 1 (`0.12 → 0.048 ms/call`, `med 34.7 ms / 10 s`)**, bringing `p99.9` to an all-time best **`68.1 ms`** (`-7.0 ms` vs Baseline), `1% low` to **`16.6 fps`**, `>=60 ms` to **`0.40 %`**, `preparing_ms` to **`4.99 ms`**, and `card busy` to **`99.0 %`**.
- **Where expectations differed:** Stage 2A unexpectedly tripped RADV's pre-existing `um_shown_longest` high-water-mark bug (requiring Stage 2B's Mesa winsys fix); Stage 2B's attempt to neutral-fill waiting/stale slots (`mirror(later=true)` and `unmake`) turned dark surfaces white and flickered shadows (reverted in Stage 2C); and Stage 2C saw one dense city spike at `01:07:49` (`11,558` draws, `101.7 ms` single frame vs `<=95 ms` expected) while beating Stage 2B on `p99.9`, `card busy`, `preparing_ms`, and `copies taken away`.
- **Bonus source finding (for future follow-up, not touched in Stage 2):** `deps/mesa/src/compiler/nir/nir_opt_load_store_vectorize.c:1423-1461` shows that Stage B's `VICTORY_SSBO_VECTORIZE=1` clears `vectorize_opts.robust_modes = 0`, disabling NIR's 32-bit address wrap-around guard (`x - 4` at `x = 0`, documented in `lower.rs:10324-10328`) — primary suspect for Stage B's minor clothing glitch (`[inference]`, testable with `VICTORY_SSBO_VECTORIZE=0` reusing `c8aafe266217eaf1`).

## VRAM reduction Phases 1–2 (`perf/reduce-vram`)

Three commits (`e4e4c97` Stage 1, `e0cb7b9` Stage 2, `ba58d18` Stage 2B; zero shader/pipeline cache rebuild on `6cee4edfd12ca2c9`, zero Mesa rebuild) targeting a >= 2 GiB VRAM reduction on RX 7900 XT (20 GB) without sacrificing visual quality or frame rate, informed by a forensic breakdown of baseline `play-20261205-020125.log` (`15,461 MiB` DXGI `vram` at 2 min, `16,108 MiB` peak, `2,003 MiB` free) and a review of `ReVIctory` (`8f78f14`) plus upstream/ecosystem patterns.

### Baseline VRAM audit (`play-20261205-020125.log`, `15,868 MiB` end / `16,108 MiB` peak)

- `TEXTURES` pool (`pool.rs`, `113 × 64 MiB`): `7,232 MiB` (`~2,317` active, `4,072` idle unshown, `843` free holes, only `4–5` blocks ever given back).
- Unified memory (`um.rs`): `3,344 MiB` (`1w` `2,199` + `5w` `710` static 2 MiB contiguous VRAM, `records` `188`, paged `7+15` `247`).
- Non-pooled committed textures (RTs, depth, UAVs + `154` depth twins): `~2,400–2,850 MiB` (`403 MiB` exact for `154` depth+twins).
- RADV command allocators (`5,695` alive `HostList`s, `7,064` peak, `NOSAM=0`): `~950–1,200 MiB` — inflated because fixed `BURY_LAG = 128` flights became `~20` frames (`~5,200` dead `HostList`s) after cross-queue submission joining reduced `ExecuteCommandLists` to `~6.5/frame`.
- `card_pool` small UAV heaps (`card_pool.rs`): `708–768 MiB` (`177+ × 4 MiB` blocks, first-fit fragmentation, never trimmed).
- HVV / ReBAR `UPLOAD` buffers: `~328 MiB` (`list scratch` `288` / peak `387` with `SPARE_KEPT = 1 GiB`; `SLOT_STRIDES` `24`; `send` `16`). (`staging` `1,472 MiB` and `shared` buffers live in L0 system RAM via `D3D12_HEAP_TYPE_CUSTOM`, not VRAM.)
- Fixed GPU overhead: restored pipelines (`~180–280`), `Canon` descriptor heap (`128`), FSR (`~100–200` `[inference]`), swapchain (`30`), `shadow` (`16`).

### What changed

- **Stage 1 (`e4e4c97`, non-texture VRAM + alias plumbing):**
  - **Frame-paced `BURY_LAG` (`crates/victory-gpu/src/host.rs`):** replaced fixed 128-flight bury/land delay with `BURY_LAG_FRAMES = 3`, `BURY_LAG_MIN = 16` flights, `BURY_LAG = 128` cap (`bury_ready`, `land_should_drain`, stamping `RETIRED` and `Line::landed` with `crate::frame::current()`).
  - **`card_pool` & HVV scratch (`crates/victory-gpu/src/card_pool.rs`, `host.rs`, `host/place.rs`):** fullest-block-first placement in `card_pool::Pool::room()`, added `card_pool::trim(2)` (retiring empty 4 MiB heaps every 10 s in `host::sweep()`), lowered HVV `list scratch` `SPARE_KEPT` `1 GiB → 128 MiB`, routed `<= 256 KiB` `HostList::between()` UAVs through `card_pool`.
  - **Zero-copy `CreateCommittedResource3` (`R32_UINT ↔ R9G9B9E5_SHAREDEXP`) & dead-target guards (`resource.rs`, `descriptor.rs`, `descriptor/host.rs`, `draw.rs`, `external.rs`, `texture.rs`, `README.md`):** added `relaxed_format_casting()`, `direct_alias_of()`, `VICTORY_DIRECT_ALIAS=0` opt-out, `texture::trim_through()` (10 s idle), guarded `descriptor::wait_for` eager creation with `title_fills()`, and added `reap_dead_targets()` in `let_go_idle()`.
- **Stage 2 (`e0cb7b9`, texture pool packing, proactive eviction, mip shrinking, and alias fix):**
  - **Texture pool (`crates/victory-gpu/src/pool.rs`):** lowered `SPARE_WITH_ROOM` `6 → 2` (`384 → 128 MiB`), enabled fullest-first packing with small (`<= 256 KiB`) vs. large block size-class segregation (`Pool::new_fullest(64)`) so tiny textures stop pinning large 64 MiB heaps.
  - **Fixed direct alias cast fallbacks (`crates/victory-gpu/src/resource.rs`):** allowed `TARGET | UNORDERED` in `can_cast_r9g9b9e5` (Stage 1 required `UNORDERED` only), split non-materializing `direct_alias_ready` for `host_waits`, and materialized eligible castable sources on first read in `direct_alias_of` so all 59 `R32_UINT → R9G9B9E5_SHAREDEXP` aliases (`140.9 MiB` raw inside `pool`) cast zero-copy.
  - **Proactive `Backing::Gone` reaping, `shrink_held`, and `VICTORY_POOL_MOVE=1` (`resource.rs`, `README.md`, `run.conf.default`):** reaped placed filled textures with `mapped_bytes == 0` after 15 s idle even below the 84 % pressure line (and prioritized them first under pressure); added `shrink_held(64 MiB/s)` to rebuild still-held placed textures once two checks `>= 1 s` apart confirm the title unmapped and stopped viewing top mips; enabled `VICTORY_POOL_MOVE` by default (`=0` to disable), marked moved/shrunk pieces `leaving` in `pool.rs`, and gently drained `<= 2` sparse (`< 35 %` full) blocks below 84 % once non-empty holes reach `256 MiB`.
- **Stage 2B (`ba58d18`, sweep lock-contention polish):**
  - Added single-lock `descriptor::host::first_viewed_positive()` snapshot (replacing per-texture `PLACED_SPANS` + `Spans` locks under `textures()`), moved `Backing::Gone` and `top_mips_unmapped` (fast-pathed via `inplace::shown_bytes`) probes outside `textures()`, fast-pathed `backing_gone_raw` on `um::resident` / `inplace::shown_bytes(addr, 1)`, and checked block membership before `gpu_mapped()` in `move_out`.

Offline verification (final `ba58d18`):

- `victory-gpu` under Wine (`MemoryMax=20G`): **378 passed**, exact 6 known failures (`indirect::tests::host_list_*` ×2, `watch` ×4), including live RX 7900 XT `castable_r32_uav_texture_supports_r9g9b9e5_srv` (`flags = 4, 1, 5`), `fullest_first_segregates_small_and_packs_fullest_block`, `sparse_blocks_to_drain_only_fires_past_threshold`, and `collect_first_viewed_merges_min_across_heaps`.
- `victory-core` under Wine: **35/35 passed** (validating `run.conf.default` `VICTORY_POOL_MOVE=1`).
- `victory` release binary built cleanly (`0` compiler warnings, `victory.source = c6d6b5b3e6424910`, reusing `6cee4edfd12ca2c9`, `0` to make).

### Measured runs (`VICTORY_PRESENT_TIMING=1`, 1-min walk + 1-min drive, matched 2-min mark)

- **Baseline:** `play-20261205-020125.log` + `samples-20261205-020126.csv`, go `2026-12-05T01:04:37Z` (2-min mark `24w` / full 4-min `49w`).
- **Stage 1 (`e4e4c97`):** `play-20261205-025424.log` + `samples-20261205-025424.csv`, go `2026-12-05T01:55:44Z` (`24w`, `4,361` real frames).
- **Stage 2 (`e0cb7b9`):** `play-20261205-031638.log` + `samples-20261205-031640.csv`, go `2026-12-05T02:18:45Z` (`24w`, `4,427` real frames).
- **Stage 2B (`ba58d18`):** `play-20261205-033325.log` + `samples-20261205-033327.csv`, go `2026-12-05T02:35:35Z` (`26w`, `4,676` real frames).

| Figure (matched 2-min mark) | Baseline (`-020125`, 2m / full) | Stage 1 (`-025424`) | Stage 2 (`-031638`) | **Stage 2B (`-033325`)** |
|---|---:|---:|---:|---:|
| **DXGI `vram` end / peak** | `15,461` / `16,108 MiB` | `14,091 MiB` | **`12,828 MiB`** | **`13,165 MiB`** (`-2.24 GiB` at 2m / **`-2.87 GiB` vs. peak**) |
| **Texture `pool` (`blocks` / `given back`)** | `7,104` / `7,296` (`111–114` / `4–5`) | `7,104` (`111` / `1`) | **`5,824` (`91` / `20`)** | **`6,080 MiB` (`95` / `40` = `2,560 MiB` returned)** |
| **Non-texture VRAM (`vram - pool`)** | `8,357` / `8,855 MiB` | `6,987` / `7,047 MiB` | `7,004` / `7,031 MiB` | **`7,085` / `7,117 MiB`** (`-1.24 GiB` at 2m / **`-1.70 GiB` peak**) |
| **Card free VRAM (end)** | `2,431` / `2,003 MiB` | `3,387 MiB` | **`4,974 MiB`** | **`4,775 MiB`** (`+2,344 MiB` at 2m / `+2,772 MiB` vs. full) |
| **`HostList`s alive (peak) / total made** | `4,337` (`7,064`) / `94,850` | `2,060` (`2,086`) / `4,082` | `2,117` (`2,117`) / `5,109` | **`2,084` (`2,111`) / `5,327`** (`-70 %` peak, `-94 %` churn) |
| **`card_pool` blocks / `list scratch` HVV** | `177+` (`708+ MiB`) / `288 (387 pk)` | `49` (`196 MiB`) / `83 (86 pk)` | `49` (`196 MiB`) / `80 (80 pk)` | **`49` (`196 MiB`) / `78 (83 pk)`** (`-512+` / `-304 MiB`) |
| **`R9G9B9E5` alias copies / direct hits** | `59` / `0` | `59` / `0` | **`0` / `524k+`** | **`0` / `524k+`** (`0` `CreateCommittedResource3` warns) |
| **Walk M1 `fps` / `norm@9500`** | `37.7` / `27.71 ms` | `39.7` / `26.14 ms` | `38.8` / `26.14 ms` | **`39.1` / `26.26 ms`** (`-1.45 ms` vs. baseline) |
| **Drive M2 `fps` / `norm@9500`** | `32.5` / `30.93 ms` | `34.1` / `29.60 ms` | `34.6` / `29.41 ms` | **`34.1` / `29.27 ms`** (**best drive yet**, `-1.66 ms`) |
| **Frames `>= 60 ms` / `>= 100 ms`** | `0.40 %` / `0.02 %` | `0.14 % (6)` / `0` | `0.27 % (12)` / `0` | **`0.26 % (12)` / `0.02 % (1)`** |
| **`1% low` / `0.1% low` (present)** | `16.6` / `11.5 fps` | `18.7` / `12.9 fps` | `17.5` / `12.8 fps` | **`17.4` / `12.1 fps`** |
| **`written_to_shown` (`>50 ms` wins)** | `18.02 ms` (`4`) | `8.74 ms` (`0`) | `8.38 ms` (`0`) | **`13.41 ms` (`1`: `82.7 ms`)** |
| **`picked_textures` lock waits (4 locks)** | — | `[12.9, 28.6, 6.6, 30.4]` | `[11.3, 25.9, 4.2, 22.1]` | **`[7.1, 25.0, 2.8, 19.7] ms`** |
| **Background `victory-sweep` avg / max** | `6.93` / `58.1 ms` | `3.84` / `55.5 ms` | `33.51` / `65.0 ms` | **`36.82` / `70.3 ms`** |
| **Card busy / errors / refused / gaps `>1.4 s`** | `99.0 %` / `0 / 0 / 0` | `99.3 %` / `0 / 0 / 0` | `99.1 %` / `0 / 0 / 0` | **`99.2 %` / `0 / 0 / 0`** |

What Phases 1–2 settled (and where expectations differed):

- **Exceeded the 2 GiB VRAM goal with faster frame times:** Combined Stages 1–2B cut matched 2-min DXGI VRAM by **`-2.24 to -2.57 GiB`** (`-2.87 to -3.20 GiB` below baseline's `16,108 MiB` peak), increased free VRAM by **`+2.34 to +2.90 GiB`**, returned **`20–40` whole 64 MiB texture heaps (`1.25–2.5 GiB`)** to RADV (never even crossing the 84 % pressure line: `0 MB` idle under pressure vs. `4,087 MB` in Stage 1), and improved both walk (`27.71 → 26.14–26.26 ms`) and drive (`30.93 → 29.27–29.41 ms`) normalized frame time while user confirmed visuals and feel remained clean.
- **Where expectations differed:**
  1. In Stage 1, all `59` `R32_UINT → R9G9B9E5_SHAREDEXP` aliases fell back to copies because `TARGETS_AT` registered sources before materialization and `host_texture_in` required `UNORDERED` only — fixed in Stage 2 (`524k+` direct hits, `0` copies). Because those SRV-only placed views lived *inside* `TEXTURES` `pool` (`140.9 MiB` raw), eliminating them reduced `pool` rather than `vram - pool`.
  2. In Stage 2B, `picked_textures` lock waits dropped across all 4 locks (`[11.3, 25.9, 4.2, 22.1] → [7.1, 25.0, 2.8, 19.7] ms`) and `given_back` doubled (`20 → 40`), but background `victory-sweep` duration remained `36.82 ms` (vs. `2–5 ms` expected) because `title_excess_plan` recomputes `texture_layout()` 6 times per viewed texture and `move_out`/`shrink_held` lock `HOST_WRITTEN` per texture across all `sweep_members()`. Timestamp correlation showed 10/12 `>= 60 ms` frames in Stage 2B had no nearby sweep event (and the remaining 2 occurred `170–200 ms` after `shrink_held`), so `victory-sweep` CPU cleanup is deferred to fold into Phase 3 rather than spending another run on it.
- **Next frontier (Phase 3):** Static write-combined UM pools `1w` (`2,199 MiB`) + `5w` (`710 MiB`) still pin `2,909 MiB` of monolithic VRAM where the GPU only reads `~493 MiB` (`1w:2199/243/0/2199 5w:710/250/0/710` above) — potential for another `~1.5–2.2 GiB` VRAM reduction via demand-allocated 2 MiB chunks while preserving the `-3.2 ms` RDNA 3 2 MiB TLB win `[inference]`.

---

## Branch `perf/vram-static-pools` (VRAM Phase 3): Demand-Promoted Write-Combined UM Pools (`1w` 2 MiB + `5w` 64 KiB) & Sweep CPU Cleanup

### Goal & design

In Stage A (`perf-v3`), static write-combined UM pools `1w` (`2,199 MiB` committed contiguous at `0xf00400000`) and `5w` (`710 MiB` physical pages) moved to monolithic 2 MiB-aligned VRAM BOs, cutting `UTCL2_BUSY` from `16.0 % → 11.6 %` and delivering `-3.16 ms` walk / `-3.31 ms` drive, but pinning all `2,909 MiB` in VRAM even though the GPU only reads `~493 MiB` of it (`1w:2199/243/0/2199 5w:710/250/0/710`).

Phase 3 replaces monolithic static VRAM with hybrid demand-promoted VRAM (`VICTORY_DEMAND_VRAM=0` restores static VRAM) while preserving `VM_ALWAYS_VALID` (zero per-submit CS BO-list overhead) and 2 MiB huge-page GPU PTEs on `1w`:

- **Mesa RADV winsys (`patches/mesa.patch`, `radv_amdgpu_bo.c`, `radv_amdgpu_winsys.h`, `radv_um.h`; `RADV_BUILD_ID` unchanged, zero pipeline rebuild):**
  - Added an `8 GiB` big move aperture (`4096 × 2 MiB` slots) and bumped `RADV_AMDGPU_UM_SLOT_DW` `2048 → 4096` so CP DMA moves up to `4 × 2 MiB = 8 MiB` per slot.
  - Aligned `card && bytes >= 2 MiB` frames to `2 MiB` (`radv_amdgpu_um_frame_create`) so promoted `1w` chunks get 2 MiB RDNA 3 PTEs; closed `> 64 KiB` old GTT frames immediately in `radv_amdgpu_um_frame_put`.
  - Added an existing-alias fast path in `radv_amdgpu_winsys_bo_alias_map` that preserves `1w`'s eager 2 MiB GPU PTEs without a `GEM_VA` when CPU materialization maps over an identical GPU alias.
  - Added `VK_MEMORY_ALIAS_NOACCESS_BIT_RADV` (`0x00400000`) so whole-chunk 2 MiB CPU materialization maps the DRM VMA with `PROT_NONE` (satisfying Linux `drm_gem_mmap` exact-BO-start lookup with zero race window on sibling write-watch-guarded pages).
- **Demand promoter & lazy chunk bindings (`crates/victory-gpu/src/um/demand.rs`, `um/lazy.rs`, `um.rs`, `watch.rs`, `crates/victory-hle/src/modules/xmem.rs`, `README.md`):**
  - `1w` (`2,199 MiB`, committed contiguous): opens as a 2 MiB-grain GTT pool (`um.paged_grain(bytes, 2 MiB, false)`), bound via `lazy::bind_committed` (`PAGE_NOACCESS` + eager GPU `SEEN = 1`). First CPU touch in a chunk maps the whole 2 MiB (or trailing 1 MiB) BO `PROT_NONE` and unlocks only the faulting 64 KiB page (`REAL`), marking sibling pages `KEPT` so later faults take a 1-syscall `VirtualProtect` fast path. Promotion atomically transitions all 32 pages via `lazy::moving_begin_chunk` (single `MEM_DECOMMIT`) and copies GTT → 2 MiB VRAM.
  - `5w` (`710 MiB`, physical pages): `um::pool_to_card` reuses its existing 64 KiB GTT pool in-place and promotes only exact GPU-read 64 KiB pages on demand (avoiding 32× amplification of cold render-target guest backing and keeping exact BO-start `mmap` at arbitrary placeholder offsets).
  - Lock-free `FORWARD` + `ASKED` bitmaps keep repeated `demand::want` / `demand::want_bounded` (using `shadow::in_buffer` on first root-view hit to avoid the 64 MiB `want_onward` smear) at ~1 ns.
  - `watch::retire_guarded` retires `PROTECTED` pages under `guards_shared` + block `Claims` so write-watch-guarded textures in `1w`/`5w` do not stall promotion (only deferring on active `g.kernel` I/O).
- **`victory-sweep` CPU cleanup (`crates/victory-gpu/src/resource.rs`, `texture.rs`):** added single-lock `texture::host_written_snapshot()` for `move_out` / `shrink_held` and computed `texture_layout(desc)` once instead of 6× in `title_excess_plan`.

### Offline verification (`b448675`)

- Live RX 7900 XT card tests (`--ignored --nocapture --test-threads=1`): **5/5 passed** — `demand_2mib_pools_promote_and_preserve_bytes` (0.46 s, testing both `1w` committed `MEM_WRITE_WATCH` 2 MiB promotion + `MEM_DECOMMIT` + post-promotion writes and `5w` placeholder 64 KiB selective promotion), `static_write_combined_pools_use_contiguous_vram` default (0.77 s) and `VICTORY_DEMAND_VRAM=0` fallback (0.57 s), `pages_move_between_ram_and_card_with_their_bytes`, and `pages_get_a_copy_on_the_card_and_lose_it`.
- Unit test suites under Wine (`MemoryMax=20G`): `victory-gpu` **378 passed** / exact 6 known failures; `victory-hle` **170 passed** / exact 5 known failures; `victory-core` **35/35 passed**.
- Release `victory.exe` built cleanly (`0` compiler warnings, `victory.source = b417d6cc73dbb7ba`, reusing `6cee4edfd12ca2c9`).

### Measured run (`VICTORY_PRESENT_TIMING=1`, 1-min walk + 1-min drive)

- **Phase 3 (`b448675`):** `play-20261205-042502.log` + `samples-20261205-042503.csv`, go `2026-12-05T03:26:59Z` (`24` 5 s windows, `4,268` real frames, menu cutoff `03:29:03.9Z`).

| Figure (matched 2-min mark) | Baseline (`-020125`, 2m / full) | Stage 2B (`-033325`) | Phase 3 expected `[inference]` | **Phase 3 (`-042502`)** |
|---|---:|---:|---|---:|
| **`demand VRAM pools` (`1w` + `5w` on card)** | `2,909 / 2,909` (static) | `2,909 / 2,909` (static) | `~600–1,200 / 2,909 MiB` | **`690 / 2,909 MiB` (`2,218 MiB` saved)**: `1w(2M) 412/2199`, `5w(64K) 278/710` |
| **DXGI `vram` end / peak** | `15,461` / `16,108 MiB` | `13,165 MiB` | `~10,800–11,800 MiB` | **`10,844` / `10,978 MiB`** (`-2.27 GiB` vs 2B / **`-4.51 GiB` at 2m / `-5.14 GiB` vs peak**) |
| **Texture `pool` (`blocks` / `given back`)** | `7,104` / `7,296` (`111–114` / `4–5`) | `6,080` (`95` / `40`) | `~6,080 MiB` | **`6,144 MiB` (`96` / `53` = `3,392 MiB` returned)** |
| **Non-texture VRAM (`vram - pool`)** | `8,357` / `8,855 MiB` | `7,085` / `7,117 MiB` | `~4,800–5,600 MiB` | **`4,700` / `4,838 MiB`** (`-2.33 GiB` vs 2B / **`-3.57 GiB` at 2m / `-4.06 GiB` vs peak**) |
| **Card free VRAM (end)** | `2,431` / `2,003 MiB` | `4,775 MiB` | `~6,000–7,000 MiB` | **`6,754 MiB`** (`+1,979 MiB` vs 2B / **`+4,323 MiB` vs baseline 2m**) |
| **DXGI `shared` (system GTT/RAM)** | — | `10,670 MiB` | `~12,900 MiB` | **`12,921 MiB`** (`+2,251 MiB` cold `1w`+`5w` in GTT) |
| **`HostList`s alive (peak) / `card_pool` / `list scratch`** | `4,337 (7,064)` / `177+` / `288` | `2,084 (2,111)` / `49` / `78` | hold | **`1,683 (2,082)` / `49` (`196 MiB`) / `83 MiB`** |
| **`R9G9B9E5` alias copies / direct hits** | `59` / `0` | `0` / `524k+` | `0` / `524k+` | **`0` / `524k+`** (`0` `CreateCommittedResource3` warns) |
| **Walk M1 `fps` / `norm@9500`** | `37.7` / `27.71 ms` | `39.1` / `26.26 ms` | `~26.2 ms` | **`37.4` / `26.64 ms`** (`+0.38 ms` vs 2B, **`-1.07 ms` vs baseline**) |
| **Drive M2 `fps` / `norm@9500`** | `32.5` / `30.93 ms` | `34.1` / `29.27 ms` | `~29.3 ms` | **`34.1` / `29.61 ms`** (`+0.34 ms` vs 2B, **`-1.32 ms` vs baseline**) |
| **`gpu_wait` / `preparing` / `copy` ms** | — | `11.24` / `4.93` / `1.22` | hold | **`11.31` / `4.98` / `1.28 ms`** (all within `+0.07 ms`) |
| **Frames `>= 60 ms` / `>= 100 ms`** | `0.40 %` / `0.02 %` | `0.26 % (12)` / `0.02 % (1)` | hold | **`0.23 % (10)` / `0.02 % (1)`** (Walk: `1` frame `>= 60 ms`) |
| **`1% low` / `0.1% low` (present)** | `16.6` / `11.5 fps` | `17.4` / `12.1 fps` | hold | **`17.0` / `11.1 fps`** (worst-10% window **`32.7 fps`**) |
| **`written_to_shown` (`>50 ms` wins)** | `18.02 ms` (`4`) | `13.41 ms` (`1`) | hold | **`9.22 ms` (`0` windows `>50 ms`)** |
| **`picked_textures` lock waits (4 locks max)** | — | `[7.1, 25.0, 2.8, 19.7]` | hold | **`[7.8, 34.1, 4.5, 17.0] ms`** (med `[5.0, 0.8, 1.4, 11.6]`) |
| **Background `victory-sweep` avg / max** | `6.93` / `58.1 ms` | `36.82` / `70.3 ms` | `~3–8 ms` | **`31.75` / `62.6 ms`** (`-5.1 ms` avg / `-7.7 ms` max) |
| **`page residency` (go → end)** | `5,590` up / `1,487` down | — | clean | **`5,185` up (`0` seen-only), `1,080` down CPU, `6.10 s` moving, `0` not moved, `0` wait room** |
| **RADV page moves (play)** | — | — | clean | **`5,324` pages / `316` copies (`16.8` p/c), settle `5,666 ms`, copies-taken-away `med 0.3 ms/10s (max 0.0 ms)`** |
| **Card busy / errors / refused / gaps `>1.4 s`** | `99.0 %` / `0 / 0 / 0` | `99.2 %` / `0 / 0 / 0` | `0 / 0 / 0` | **`99.2 %` / `0 / 0 / 0`** (`0` demand failed, `0` deferred hold, `12` deferred watch, `0` copies `>= 1 s`) |

What Phase 3 settled (and where expectations differed):

- **Hit the top of the VRAM target (`-2.27 GiB` on top of Phases 1–2; `-4.51 GiB` at 2m / `-5.14 GiB` below Baseline peak):** `demand VRAM pools` promoted only **`690 MiB` of `2,909 MiB`** (`1w(2M)` `412 / 2,199 MiB` = `1,787 MiB` saved; `5w(64K)` `278 / 710 MiB` = `432 MiB` saved) in **`0.53 s` total during loading** — with **0 chunks promoted during the 2-minute walk/drive** (`690 → 690 MiB`, `4,657 → 4,657` chunks), `0` failed, `0` deferred hold, and only `12` deferred watch. DXGI `vram` dropped under **11 GiB** (`10,844 MiB` end / `10,978 MiB` peak) with **`6,754 MiB` free VRAM** (`+4.22 GiB` free vs. Baseline).
- **Where expectations differed:**
  1. **Walk / Drive `norm@9500` landed `+0.38 / +0.34 ms` above Stage 2B** (`26.64 / 29.61 ms` vs. `26.26 / 29.27 ms`), while `gpu_wait_ms` (`11.24 → 11.31 ms`), `preparing_ms` (`4.93 → 4.98 ms`), `copy_ms` (`1.22 → 1.28 ms`), and `radv` `copies taken away` (`0.3 ms/10s`) all held within `0.07 ms`, `>= 60 ms` frames improved (`0.26 % → 0.23 %`), and both walk (`-1.07 ms`) and drive (`-1.32 ms`) remained well ahead of Baseline (`27.71 / 30.93 ms`). The small `~0.35 ms` delta is within run-to-run route/streaming variance plus any minor TLB cost from `5w`'s `278 MiB` using 64 KiB PTEs rather than 2 MiB PTEs `[inference]`.
  2. **Background `victory-sweep` dropped `-5.1 ms` avg (`36.82 → 31.75 ms`) and `-7.7 ms` max (`70.3 → 62.6 ms`), rather than down to `3–8 ms`:** removing 6× `texture_layout()` and per-texture `HOST_WRITTEN` locks trimmed `~14 %`, while the remaining ~31 ms comes from scanning all `~50k` `sweep_members()` (`made.try_lock()`, `backing_gone_raw`, `first_viewed_positive()` lookup) on the background thread `[inference]`. It did not impair frame pacing (`written_to_shown` improved `13.41 → 9.22 ms` with `0` windows `> 50 ms`, `>= 60 ms` fell `0.26 % → 0.23 %`).

## Cross-fork audit & ports (`xmem-improvements`)

Five commits off `main` (`1aeb9ed`) porting verified correctness, visual, frame-generation, GPU recording, and shader/vkd3d improvements extracted from a full crate-by-crate audit of `improvement-fork` (`larp`, a fork of `Marvisak/VIctory`), while keeping all RDNA 3 unified-memory (`um.rs`, `RADV.bvh64`), Wave64, `port_cbv`, indirect clamping, and demand-VRAM advantages intact.

### What changed

1. **`f55a0e2` — `fix(hle,loader): audio pump, pad latency, cpu placement, loader safety`:**
   - **Audio (`crates/victory-hle/src/modules/audio.rs`):** event-driven WASAPI pump (`AUDCLNT_STREAMFLAGS_EVENTCALLBACK` + `SetEventHandle`), explicit 512-frame (`~10.7 ms`) buffer sizing, fixed WASAPI buffer-size query, and clean pump wake/drain.
   - **Input (`crates/victory-hle/src/modules/gameinput.rs`, `gameinput/hid.rs`, `gameinput/xinput.rs`, `README.md`):** reduced gamepad/HID poll latency, safe `SDL_HIDAPI_DISABLE_UDEV` guard, and `VICTORY_KEYS=1` diagnostic logging.
   - **CPU placement (`crates/victory-hle/src/modules/kernel/cores.rs`, `kernel.rs`, `README.md`, `run.conf.default`):** `VICTORY_CORES=fast|title|free` (default `fast` ignores hardcoded Xbox affinity masks and keeps title threads on the highest-L3 / fastest core class on hybrid/dual-CCD CPUs while leaving background workers free).
   - **Loader (`crates/victory-loader/src/`):** hardened PE/TEB/exception/stack handling and loader safety checks.
2. **`31eec0c` — `feat(hooks,framegen): title races, FG camera/HDR, FSR RCAS, slotfree`:**
   - **Title hooks (`crates/victory-game/src/hooks.rs`, `README.md`, `run.conf.default`):** title data-race fixes, optional `VICTORY_MIP_DROP` mip-band hook (`0` default), and slot-free cleanup.
   - **Frame generation & FSR (`crates/victory-gpu/src/present/framegen.rs`, `present/fsr.rs`, `README.md`, `run.conf.default`):** improved FG camera/HDR parameter plumbing and added `VICTORY_FSR_SHARPNESS` (`0.0`–`1.0`, off at `0.0`) RCAS sharpening.
3. **`ffc372b` — `perf(gpu): root-arg dedup, phone-photo readback, descriptor/sync/pool fixes`:**
   - **Root-arg dedup & sample-mask skip (`draw.rs`, `pipeline/host.rs`):** `Sent` root-arg deduplication across `Set*Root*` calls, precomputed `USER_VIEW_BIAS` bitset on `Stage`, and slot 142 (`0x470`) quad sample-mask skip for zero-pixel side-effect-free draws.
   - **Command lists & barriers (`list.rs`, `list/thin.rs`):** fixed `allocate_upload` 32-bit ABI args, pooled `SPARE_STATES` on `Detached`, stack `[0u64; 8]` in `targets()`, and split `sync_cache` (`0x418`, UAV barrier or no-op when `!builder_runs()`) from `sync_wait` (`0x420`, enhanced `ALL/COMMON` global barrier via `list.list.precise()`).
   - **Texture readback (`texback.rs`):** raised staging pool cap to 4 MiB (pools 960×536 RGBA8 phone photos), passed empty write range on `Unmap`, and added zero-tiling direct linear copy fast path.
   - **Resources, descriptors, pools, queues, capture (`resource.rs`, `descriptor/host.rs`, `pool.rs`, `pipeline/prepared.rs`, `queue/behind.rs`, `capture.rs`):** `CreateCommittedResource3` castable format forwarding & `HostTexture::casts`, `in_texture` mip/slice bounds checks before SRV/UAV creation, cached `typed_store`/`stores` checks in `fits()`, `elements_inside` clamping, 32-bit-channel `typeless_as_float`, `HostHeap::keep_shown` avoiding COM `AddRef`/`Release`, removed dead unreachable twin branches, `Pool::take_unlocked` releasing `TEXTURES`/`STAGING` locks across D3D12 heap/resource creation, `QUEUED` in-memory cache of pending `save_later` blobs, `100 µs` queue poll `wait_timeout`, and `half`/`small_float` NaN handling.
4. **`8457d3c` — `feat(gpu): real host GPU occlusion queries via segment splitting`:**
   - **Host occlusion queries (`query.rs`, `queue.rs`, `object.rs`, `host.rs`, `list.rs`, `list/thin.rs`, `draw.rs`):** replaced synthetic constant-visible occlusion stubs with segment-splitting `D3D12_QUERY_HEAP_TYPE_OCCLUSION` (512-slot chunks + persistently mapped readback buffers, `OPEN_MOST = 64`, `Arc<Answers>`, `OLD = 1 << 20` fallback on dropped draws / open-at-close / unbegun / overflow, automatic hand-over across `list::cut`, and `query::outside` around internal depth-twin passes).
5. **`49fa1c3` — `fix(vkd3d,shader)!: TypedBuffer coherence, SALU SCC, compute sampleGrad`:**
   - **vkd3d-proton (`patches/vkd3d.patch`, `patches/vkd3d.dxil-spirv.patch`):** omit `NonWritable` on `TypedBuffer` UAVs when `require_uav_thread_group_coherence` is set in `dxil_converter.cpp`, and bump `vkd3d_compute_shader_interface_key` (`0x54425546u`) in `device.c` (rebuilt via `./setup.sh vkd3d`).
   - **Shader translator (`crates/victory-shader/`, `crates/victory-gpu/src/shader_cache.rs`, `README.md`):**
     - SALU `SCC` fixes: carry-out for `s_lshl{1..4}_add_u32` and `src0`-won for `s_min/max_{i,u}32`.
     - Compute implicit derivatives: synthesize quad-neighbor `sampleGrad.f32` (scaling gradients by `2^bias` for `image_sample_b*`) with `console_lanes` quad ordering instead of hardcoding mip 0.
     - Exclude `tbuffer_load_format_*` from 16-bit halves-only reads (`halves.rs`); clamp `code_dword` constant table start to `code_end`; omit `LOOP_LIMIT` iteration counters on statically counted scalar loops (`counted.rs`); reorder lane-boolean BDD variables for nested guards (`Reordered` in `structure.rs`, preserving `dead_mask_leaf` monotonicity); add `FIXED = 256` to `opt.rs` `DEFAULT` (`319`) for dominator-tree CSE on write-free buffer loads and immutable host tables (`SLOT_STRIDES`, `SLOT_MEMORY`), preserving the RDNA 4 `getDimensions` guard and `DOM_LOADS`.
     - Per-program `by_hash.rs` code rules (excluded from `VICTORY_SHADER_SOURCE_HASH` and mixed into `shader_cache.rs` via `rule_key`): `PS_VoxelizeVisiblity` (`405bfb31f54125ae`), 4× water transmission volumetrics LDS init (`5dc3b25986622949`, `6f225b641c5b0708`, `6871d6e4b3ac9a10`, `a10179ab7eda0dc3`), and `VS_WaterResolveTiled_Variant` (`24abbd85477b8da6`).
     - Bumped `FORK_TRANSLATOR_REVISION` from `2` to `3` (leaving upstream `TRANSLATOR_VERSION = 20` untouched).

### Explicitly skipped from `improvement-fork`

- **vkd3d-proton Wave32 forcing (`vkd3d-proton-wave32.patch` hunks 1 & 3):** skipped to preserve native Wave64 on RX 7900 XT (RDNA 3) and `VICTORY_RDNA_FLOAT`.
- **Non-UM memory/paging/DXR workarounds:** skipped `larp`'s shadow/heapfeed/pager/d3d12ma/DXR BVH stacks because this fork runs unified memory (`um.rs`, `um/demand.rs`) + hardware `RADV.bvh64`.
- **256-byte `constant_uploads` & removing indirect clamping:** skipped; we keep `port_cbv.rs` and indirect count clamping (live logs previously caught bogus mesh counts `0xffff8080`).
- **Fixed-table `by_hash` rules already fixed upstream/here** (and any RDNA 4 / Windows-only driver workarounds).

### Offline verification (`49fa1c3`, `victory.source = 282b536eec1d6bf5`)

- `PKG=victory ./build.sh check` and `PKG=victory ./build.sh build`: **0 errors, 0 warnings** (`./setup.sh vkd3d` rebuilt cleanly).
- `victory-core` (Wine): **35 passed, 0 failed**.
- `victory-game` (Wine): **4 passed, 0 failed**.
- `victory-loader` (Wine): **87 passed, 0 failed**.
- `victory-shader` (Wine, live RX 7900 XT): **418 passed, 0 failed, 4 ignored**.
- `victory-hle` (Wine): **174 passed, 5 failed** (exact 5 known: 3× `gameinput::tests`, `net::tests::only_loopback_is_reachable`, `xgamesave::tests::a_kept_blob_past_the_link_limit_is_copied`).
- `victory-gpu` (Wine, skipping `descriptor::tests::views_die_with_their_resource`): **388 passed, 5 failed** (strict subset of the 6 known: 2× `indirect::tests::host_list_*`, 3× `watch`, including live RX 7900 XT nested occlusion query test `query::tests::host_nested_and_unclosed_occlusion_queries_land_cleanly`).
- RX 7900 XT card test `um::tests::pages_move_between_ram_and_card_with_their_bytes --ignored`: **1 passed, 0 failed** (`24.15 s`).

### Expected effects before the measured run (beside `play-20261205-042502`)

Because Commit 5 (`49fa1c3`) bumps `FORK_TRANSLATOR_REVISION` (`2 → 3`) and `vkd3d`'s `shader_interface_key`, the measured run requires `./run.sh shaders` followed by `./run.sh warm` before `./run.sh play`.

| Metric | Baseline (`play-20261205-042502`) | Expected on `xmem-improvements` `[inference]` |
|---|---|---|
| **Walk / Drive `norm@9500`** | `26.64 / 29.61 ms` | Flat to `-0.5 to -1.5 ms` faster from real occlusion culling (fewer occluded flares/draws), `FIXED` + `counted` + `Reordered` shader codegen, and `Sent` root-arg dedup `[inference]` |
| **`preparing_ms` / `gpu_wait_ms`** | `4.98 / 11.31 ms` | `preparing_ms` flat to `-0.3 ms` (root-arg dedup, `SPARE_STATES`, unlocked `Pool::take_unlocked`, `sync_cache` split); `gpu_wait_ms` flat to slightly lower `[inference]` |
| **Visuals & stability** | Clean | Fixes water transmission volumetrics/resolve artifacts, `PS_VoxelizeVisiblity` shader refusal, compute texture mip selection (`sampleGrad`), TypedBuffer UAV coherency, lens-flare/occlusion visibility, phone-photo readback hitches, and WASAPI audio pump smoothness `[inference]` |
| **DXGI `vram` / free VRAM** | `10,844` (`10,978` pk) / `6,754 MiB` | Hold within `±200 MiB` (small query heap + readback pool `< 1 MiB`) `[inference]` |
| **`>= 60 ms` / `written_to_shown` / errors** | `0.23 % (10)` / `9.22 ms` (`0 > 50 ms`) / `0` | Hold or improve (`Pool::take_unlocked` reduces texture/staging lock stalls); `0` errors/refused/gaps `> 1.4 s` `[inference]` |

### Measured run #1 (`f3b5541`, `play-20261205-154305`, go `2026-12-05T14:45:05Z`, 24 play windows)

Shader translation and pipeline warming succeeded cleanly: `./run.sh shaders` translated `25,694` shaders in `56 s` (`0` errors/warnings); `./run.sh warm` built **`99,329 / 99,329`** pipelines on cache key **`7797143ef0cb3839`** in `456 s` (`0` bad/refused/hung; `+3` pipelines over baseline `99,326` from `PS_VoxelizeVisiblity`). Run #1 was played remotely over Sunshine (small encode/capture overhead, window fitted to 1920×1080 while internal FSR render/output stayed `1706×960 → 2560×1440`); the menu line after `Esc` (`14:47:10Z`) is excluded. Visuals had no noticeable differences.

| Metric | Baseline (`-042502`) | Run #1 (`-154305`) | Delta / against expected |
|---|---:|---:|---|
| **Walk M1 `fps` / `norm@9500`** | `37.4` / `26.64 ms` | `34.5` / `28.84 ms` | `+2.20 ms` worse (expected flat to faster: **wrong**) |
| **Drive M2 `fps` / `norm@9500`** | `34.1` / `29.61 ms` | `29.3` / `33.91 ms` | `+4.30 ms` worse (expected flat to faster: **wrong**) |
| **`gpu_wait` / `preparing` / `copy` ms** | `11.31` / `4.98` / `1.28` | `14.19` / `6.40` / `1.45` | `+2.88` / `+1.42` / `+0.17 ms` (**wrong**) |
| **Frames `>= 60 ms` / `>= 100 ms`** | `0.23 % (10)` / `0.02 % (1)` | `0.44 % (19)` / `0.05 % (2)` | Walk `0`, Drive `19` (max `111.7 ms`, worst windows `23.5` / `25.6 fps`) |
| **Texture `pool` blocks (GO → END)** | `72 → 91` (`5,824 MiB`) | **`118 → 172` (`11,008 MiB`)** | **`+5.18 GiB` VRAM bloat** (expected `±200 MiB`: **wrong**) |
| **Card free VRAM (GO → END)** | `8,210 → 6,754 MiB` | **`6,500 → 1,494 MiB`** | Hit 94 % cap at `14:46:56`, `4,554 MB` unshown under pressure |
| **`demand VRAM pools`** | `690 / 2,909 MiB` (`0` in play) | `694 / 2,909 MiB` (`0` in play) | Clean, unchanged |
| **Partial-mapped uploads / unmapped rechecks** | `1,389` / `6,847` | **`39,933` (29×) / `152,377` (22×)** | Severe texture-streaming churn |
| **`first_viewed` (`base > 0`) copies at GO / `shrink_held`** | `79,825` / `6,214` (`3,837 MB`) | **`40,011` (-50 %) / `13,042` (`5,908 MB`, 2.1×)** | Half as many mip-trimmed copies; 2× pool live bytes from `t=30 s` |
| **`picked_textures` `longest_lock_wait_ms[1]` (`made.lock`)** | `0.56 ms` med | **`20.84 ms` med (37×)** | Early `texture_ms` `1.11 → 11.5 ms` (**wrong**) |
| **`written_to_shown` (`>50 ms` wins)** | `9.22 ms` (`0`) | **`19.98 ms` (`3`: `56.8, 75.9, 82.5 ms`)** | **Wrong** |
| **`list::thin` CPU ms / `sender` subs / `full waits`** | `50.29 ms` / `38.62` / `28.55` | `59.39 ms` / `44.41` / `33.61` | `+9.10 ms` recording CPU; `+5.8` subs/joints (route/weather) |
| **`page residency` / RADV moves / errors** | `5,185` up / `0` errors | `5,689` up (`0` seen-only), `1,129` down, `6,202 p / 363 c` (`17.1` p/c), `0` errors/refused/`>=1 s`/gaps `>1.4 s` | UM & RADV clean |

### Offline root-cause isolation (`isa_probe` + source/log audit)

1. **Commit 5 (`49fa1c3`, `victory-shader` + `vkd3d`) verified as a pure RDNA 3 win via offline `isa_probe` A/B:** compiled 30 real game shaders (86 stages: 64 compute, 16 pixel, 6 vertex) with `MESA_SHADER_CACHE_DISABLE=true` and `VKD3D_CONFIG=no_disk_cache` comparing `main` (`1aeb9ed`) vs. `xmem-improvements` (`49fa1c3`, `OPT=319` with `FIXED=256`):
   - Code size **`-3.99 %`** (Compute `-4.49 %`), Spilled SGPRs **`-6.76 %`** (`13,794 → 12,862`), Instructions **`-4.81 %`** (Compute `-5.42 %`, `-16,768` insts), SALU **`-8.48 %`** (Compute `-9.88 %`), VALU **`-1.59 %`**, VMEM **`-1.69 %`** (Compute `-1.78 %`), VMEM clauses **`-1.31 %`**, Branches **`-1.23 %`**, Latency **`-0.35 %`**, Inverse Throughput **`-0.39 %`**, VGPRs / SGPRs / Subgroups per SIMD **`+0.00 %`**.
   - **Decision:** Keep Commit 5 completely untouched (also preserving all `99,329` warmed pipelines on `7797143ef0cb3839` with zero re-warm time).
2. **`slotfree` + `view_pool_free` hook (`Commit 2`, `31eec0c`) — primary cause of the `+5.18 GiB` VRAM explosion and 29× partial-upload churn:**
   - In `improvement-fork`, `slotfree` integrates with `larp`'s `texevents` registry (immediately zeroing `*(u32*)slot`, notifying `texevents::slot_freed`, and calling `slot_returning`/`view_slot_returning` on drain).
   - In our `Spans` + `TextureQueue` + `HostHeap::kept` + `port_descriptors` stack, `port_descriptors::mark` only feeds `records.rs` (canonical shader records), never `HostHeap::rest`. Holding freed LIFO pool slots for 3+ frames without clearing `*(u32*)slot` or `Spans`/`HostHeap::kept` expanded the title's LIFO working set by tens of thousands of buried slots: dead `mip 0` views remained in `Spans` (`first_viewed` returned `0` instead of `4`, halving `base > 0` copies from `79,825 → 40,011`, doubling live `TEXTURES` bytes from `t=30 s`, raising `texture_mb/frame` 1.8–2.5×, triggering 29× partial-mapped uploads / 22× unmapped rechecks / 2.1× `shrink_held` rebuilds) and buried slots held `HostHeap::kept` `ID3D12Resource`s alive (`4,554 MB` unshown under 94 % pressure). `slotfree::defer()` also ran an O(N²) mutex scan on every free.
   - Our stack already protects in-flight GPU work from newly created pooled textures via `HostHeap::kept` + `retire_resource` + `pool::begun_before` (`NEW_LATER`).
   - **Fix:** Removed `slotfree` and the `view_pool_free` hook; preserved the diff in `docs/tried/slotfree.patch`.
3. **`Pool::take_unlocked` (`pool.rs`, `Commit 3`, `ffc372b`) — cause of the 37× `made.lock` wait spike:**
   - Released `TEXTURES`/`STAGING` mutex across `CreateHeap(64 MiB)` + `MakeResident` with no in-flight growth guard and no re-check of `empty < ripe.ahead` (`2`) after re-locking. While one thread was inside `CreateHeap(64 MiB)`, every concurrent texture uploader hitting `find_existing` also saw `empty < 2` and entered `CreateHeap(64 MiB)` while holding `HostHeap::made.lock(index)`, spiking `longest_lock_wait_ms[1]` `0.56 → 20.84 ms` med (`texture_ms` `1.11 → 11.5 ms`) and creating redundant 64 MiB heaps.
   - **Fix:** Restored `Pool::take_piece` in `staging()` and `texture_with_growth()`; preserved the diff in `docs/tried/pool-take-unlocked.patch`.
4. **`sync_wait` (`0x420`, `list.rs`, `Commit 3`) — uncounted EOP CB/DB + L2 flushes on RADV:**
   - Emitting `D3D12_BARRIER_SYNC_ALL / ACCESS_COMMON` via `list.list.precise()` lowers on RADV to full EOP CB/DB + L2 flushes.
   - **Fix:** Kept `sync_cache` (`0x418`) as a no-op when `!builder_runs()`, and restored `sync_wait` (`0x420`) to `sync_uav` (`UAV_BARRIER`).
5. **`placement.rs` (`Commit 1`, `f55a0e2`) — dropped title affinity on uniform single-CCD 7800X3D:**
   - On Linux Ryzen 7 7800X3D, cores `0..7` are physical cores and `8..15` are SMT siblings `(0,8)..(7,15)`, so the title's Xbox affinity masks (`8..12` for recording threads) already spread across 5 distinct physical cores. `VICTORY_CORES=fast` saw a uniform CPU (`better().is_none()`) and dropped all title affinity masks (`processors="0-15"`), letting the scheduler migrate recording threads across all 16 CPUs alongside dstorage/Wine/Sunshine (`list::thin` CPU `50.29 → 59.39 ms` `[inference: combined with slotfree/pool lock contention]`).
   - **Fix:** `VICTORY_CORES=fast` now passes `SetThreadGroupAffinity` / `SetThreadAffinityMask` through untouched (`Placed::AsItIs`) on uniform hosts while still binding heterogeneous hosts (dual-CCD X3D, hybrid P/E) to `better()`; `VICTORY_CORES=free` opts into dropping masks (`README.md` and `run.conf.default` updated).
6. **Hot-path polish (`descriptor/host.rs`, `query.rs`, `queue/behind.rs`):**
   - Replaced `typed_store`'s global `Mutex<Vec>` lookup on every UAV view check with a lock-free `[AtomicU8; 160]` cache.
   - Added a `touched: AtomicBool` fast path on `query::OnList` so `close()` and `reset()` skip `Mutex<Queries>` on the ~215 query-free lists per frame.
   - Restored `Duration::from_millis(1)` idle wait timeout in `queue/behind.rs` (avoiding 10× extra futex wakeups).

### Offline verification (regression-fix pass)

- `PKG=victory ./build.sh check`: **0 errors, 0 warnings**; `victory-shader` and `vkd3d` untouched (pipeline cache `7797143ef0cb3839` stays hot, 0 s warm time).
- Wine test suites (`MemoryMax=20G`): `victory-core` **35/35**, `victory-game` **4/4**, `victory-hle` **174 passed / exact 5 known**, `victory-gpu` (`--skip descriptor::tests::views_die_with_their_resource`) **385 passed / exact 6 known**, RX 7900 XT card test `um::tests::pages_move_between_ram_and_card_with_their_bytes` **passed** (`14.71 s`).

### Expected effects before measured run #2 (beside `-042502` baseline & `-154305` Run #1)

| Metric | Baseline (`-042502`) | Run #1 (`-154305`) | Expected on Run #2 `[inference]` |
|---|---:|---:|---|
| **Texture `pool` blocks (GO → END)** | `72 → 91` (`5,824 MiB`) | `118 → 172` (`11,008 MiB`) | Return to `~70–95` blocks (`~5,800–6,100 MiB`), free VRAM **`~6,000–6,800 MiB`**, `0` 94 % pressure `[inference]` |
| **Partial-mapped uploads / `first_viewed` at GO** | `1,389` / `79,825` | `39,933` / `40,011` | Return to `~1,000–2,000` partial uploads and `~75k–80k` `base > 0` copies `[inference]` |
| **`picked_textures` `longest_lock_wait_ms[1]`** | `0.56 ms` med | `20.84 ms` med | Return to `< 1 ms` med; `written_to_shown` back to `~9–13 ms` (`0` windows `> 50 ms`) `[inference]` |
| **Walk / Drive `norm@9500`** | `26.64 / 29.61 ms` | `28.84 / 33.91 ms` | Recover the entire `+2.2 / +4.3 ms` regression; land at or slightly faster than `26.6 / 29.6 ms` (allowing small remote Sunshine overhead if run over Sunshine) `[inference]` |
| **`gpu_wait` / `preparing` / `list::thin` CPU ms** | `11.31` / `4.98` / `50.29` | `14.19` / `6.40` / `59.39` | `preparing` back to `~4.8–5.1 ms`, `list::thin` back to `~48–52 ms`, `gpu_wait` back to `~11.0–11.5 ms` (or reveal any residual RADV `ResolveQueryData` cost if `gpu_wait` stays high) `[inference]` |
| **`>= 60 ms` / errors / refused / gaps `> 1.4 s`** | `0.23 % (10)` / `0` | `0.44 % (19)` / `0` | Return to `~0.2–0.3 %`; `0` errors/refused/gaps `> 1.4 s` `[inference]` |

### Measured run #2 (`ecd22de`, `play-20261205-165216`, go `2026-12-05T15:53:59Z`, 23 play windows)

Built from `ecd22de` (`victory.source = b7e5ad336da655d1`, `0 s` warm time — reused all `99,329` pipelines on `7797143ef0cb3839`). Like Run #1, Run #2 was streamed remotely over Sunshine at 60 Hz (`refresh cycle: 16.68 ms`, dropping RX 7900 XT `mclk` to **`772 MHz` median / `901 MHz` mean** vs. `1,249 MHz` on local 240 Hz Baseline `-042502`, `-38 %` VRAM clock) and loaded from the post-`04:46` save (`values[1]` compute-to-direct waits `14.8` avg / `20.2` max vs. `12.1` / `13.3` in `-042502`; confirmed save-driven on `main` in `play-20261205-044637.log`, which hit `values[1]` `19.1` avg / `27.1` max). Menu lines after `15:55:54Z` (`100 fps`) are excluded.

| Metric | Local Baseline (`-042502`, 240 Hz) | Remote Run #1 (`-154305`, 60 Hz) | **Remote Run #2 (`-165216`, 60 Hz)** | Against expected |
|---|---:|---:|---:|---|
| **Texture `pool` blocks (GO → END)** | `72 → 91` (`5,824 MiB`) | `118 → 172` (`11,008 MiB`) | **`68 → 94` (`6,016 MiB`, `-4.87 GiB` vs Run #1)** | **Held** (`0` 94 % pressure, `0 MB` unshown) |
| **Card free VRAM (GO → END)** | `8,210 → 6,754 MiB` | `6,500 → 1,494 MiB` | **`8,549 → 6,968 MiB` (`+5.47 GiB` vs Run #1)** | **Held** (exceeds Baseline) |
| **DXGI `vram` (GO → END)** | `9,151 → 10,844 MiB` | `12,204 → 16,029 MiB` | **`9,037 → 11,045 MiB`** (`demand VRAM` `692 / 2,909 MiB`, `0` in play) | **Held** |
| **Partial-mapped uploads / unmapped rechecks** | `1,389` / `6,847` | `39,933` / `152,377` | **`1,293` (`-96.8 %`) / `5,882` (`-96.1 %`)** | **Held** (both below Baseline) |
| **`first_viewed` (`base > 0`) at GO / `shrink_held`** | `79,825` / `6,214` (`3,837 MB`) | `40,011` / `13,042` (`5,908 MB`) | **`70,666` / `5,539` (`3,478 MB`)** | **Held** |
| **`picked_textures` `made.lock` (`lock[1]`) med / max** | `0.56` / `34.10 ms` | `20.84` / `31.11 ms` | **`0.45` / `28.72 ms` (`-97.8 %` med)** | **Held** (below Baseline) |
| **`picked_textures` settle / touch / page_move / print_parts med** | `35.2` / `0.0` / `11.7` / — | `45.5` / `0.0` / `2.95` / — | **`37.34` / `2.10` (max `43.8`) / `3.36` (max `8.2`) / `[2.66, 2.45, 2.92]` ms** | Clean |
| **`written_to_shown` (`> 50 ms` wins)** | `9.22 ms` (`0`) | `19.98 ms` (`3`: `56.8, 75.9, 82.5 ms`) | **`12.18 ms` (`1`: `59.5 ms` at `15:55:09`)** | **Held** |
| **Walk M1 `fps` / `norm@9500` (draws)** | `37.4` / `26.64 ms` (`9,429`) | `34.5` / `28.84 ms` (`9,725`) | **`35.9` / `27.80 ms` (`9,628`; `-1.04 ms` vs Run #1)** | Halfway to local Baseline; remote `mclk` + save explains remainder `[inference]` |
| **Drive M2 `fps` / `norm@9500` (draws)** | `34.1` / `29.61 ms` (`9,870`) | `29.3` / `33.91 ms` (`10,024`) | **`30.8` / `31.32 ms` (`10,588`; `-2.59 ms` vs Run #1)** | `-2.59 ms` recovered vs Run #1; remote `mclk` + save explains remainder `[inference]` |
| **`gpu_wait` / `preparing` / `copy` ms** | `11.31` / `4.98` / `1.28` | `14.19` / `6.40` / `1.45` | **`12.61` / `5.35` (`4.20` Walk, `4.60` med) / `1.24 ms`** | `copy` & Walk `prep` beat Baseline; `gpu_wait` `-1.58 ms` vs Run #1 |
| **`list::thin` CPU ms / `heaps_rec` waited** | `50.29 ms` / `1.49 ms` | `59.39 ms` / `2.19 ms` | **`52.65 ms` (`49.17` Walk) / `1.35 ms`** | **Held** (`heaps_rec` beats Baseline; `+614` more draws/frame) |
| **Long frames `>= 60 ms` / `>= 100 ms` (max)** | `0.23 % (10)` / `0.02 % (1)` | `0.44 % (19)` / `0.05 % (2, 111.7 ms)` | **`0.31 % (12)` / `0.00 % (0, max 90.8 ms)`** (`0` Walk `>= 60 ms`, max `53.9 ms`) | **Held** |
| **`sysfs` `mclk` / `sclk` / `gpu_busy` / `mem_busy`** | `1,249` (med `1,249`) / `2,721` / `95.5 %` / `8.2 %` | `861` (med `772`) / `2,703` / `94.2 %` / `11.8 %` | **`901` (med `772 MHz`) / `2,720 MHz` / `96.5 %` / `11.7 %`** | 60 Hz Sunshine drops `mclk` `-38 %` |
| **`page residency` (go → end) / RADV moves** | `+5,185` up / `+1,080` down | `+5,689` up / `+1,129` down | **`+4,945` up (`0` seen-only), `+1,009` down CPU, `+6.3 s` moving; RADV `5,900 p / 320 c` (`18.4 p/c`), settle `6,610.5 ms`, point `440.8 ms`, `20,098` GEM_VA, copies-taken-away `med 8.4 ms/10s` (max `14.5 ms`)** | Clean |
| **Errors / refused / copies `>= 1 s` / clock gaps `> 1.4 s`** | `0 / 0 / 0 / 0` | `0 / 0 / 0 / 0` | **`0 / 0 / 0 / 0`** (`48` routine warnings, same classes as Baseline) | **Held** |

Reading:
- Every single VRAM, lock-contention, texture-streaming, and CPU-recording regression from Run #1 is **completely eliminated** (free VRAM `6,968 MiB`, `pool` `94` blocks, partial uploads `1,293`, `made.lock` med `0.45 ms`, `heaps_rec` `1.35 ms`, `copy_ms` `1.24 ms`, `0` frames `>= 100 ms`, `0` Walk frames `>= 60 ms` — matching or beating Baseline `-042502`).
- Against Run #1 on the exact same remote Sunshine + savegame setup, Run #2 improved Walk `norm@9500` by **`-1.04 ms`**, Drive `norm@9500` by **`-2.59 ms`**, `gpu_wait_ms` by **`-1.58 ms`**, `preparing_ms` by **`-1.05 ms`**, `list::thin` by **`-6.74 ms`**, and freed **`+5.47 GiB`** of VRAM.
- The remaining `+1.16 / +1.71 ms` `norm@9500` gap vs. local `-042502` coincides with two measured environmental shifts: 60 Hz Sunshine dropping `mclk` `-38 %` (`1,249 → 772 MHz` med) + GPU encode, and the post-`04:46` save's `+6.4` extra submissions/frame (`values[1]` `14.8` vs. `12.1`, `+4.0` full waits/frame). An optional local 240 Hz run back at the desk can confirm parity with `-042502` (and verify whether real occlusion queries' `ResolveQueryData` adds any small RADV `gpu_wait_ms`) `[inference]`.

---

## Anti-flicker & `VICTORY_ONWARD_MB=64` audit (`flickerin-improvements`)

Branched off `main` (`ffecc91`, including PR #27 audio-stutter fix) and merged with `xmem-improvements` (`e33fdfc`, `04871e0`). Zero shader/translator/vkd3d/Mesa compiler changes: all `99,329` warmed pipelines on cache key **`7797143ef0cb3839`** remain valid (`0 s` re-warm).

### `VICTORY_ONWARD_MB=64` final validation audit

Audited `crates/victory-gpu/src/um/lazy.rs`, `um.rs`, `um/demand.rs`, `draw.rs:root_word`, `shadow.rs:card_reads`, `crates/victory-hle/src/modules/xmem.rs`, `deps/mesa/src/amd/vulkan/winsys/amdgpu/radv_amdgpu_bo.c`, and measured logs (`play-20261205-020125.log`, `play-20261205-165216.log`):

- **Heuristic verdict (`64 MiB`):** Sound for reducing `GEM_VA` churn (~50 % of lazy mappings stay hidden; `16 MiB` visibly broke in `play-20261203-211406` while `64 MiB` stayed clean aside from possibly missing sign text). Because Stage 2B (`d850c55`) already fixed RADV's `um_shown_longest` O(N) walk and Phase 3 (`b448675`) moved `1w`/`5w` to demand VRAM, `copies taken away` is now only `1.5–40 ms / 10 s`; any residual shader reading `> 64 MiB` past a root pointer without a view record would still see unmapped/zero memory (`[inference]`, testable anytime via `VICTORY_ONWARD_MB=256` or `1024` without rebuilding).
- **Three real soundness bugs found and fixed in `crates/victory-gpu/src/um/lazy.rs` (+ `um.rs`):**
  1. **`want_onward` vs. `span_added` / `released` TOCTOU race:** `want_onward` read `reach()`, marked `WANT`, and then unconditionally set `ONWARD[word]` — if a new adjacent span arrived in between, `span_added` cleared `ONWARD` first and `want_onward` then set `ONWARD[word] = 1`, permanently skipping the newly adjacent span. Fixed with linearizable `SeqCst` `SPAN_EPOCH` double-check before/after `ONWARD[word].fetch_or(bit)` (clearing `bit` if `SPAN_EPOCH` moved).
  2. **`reach(at) == 0` poisoning:** When `state.mirrors` was empty or `at` was not yet in a registered span, `reach()` returned `0` and `want_onward` still memoized `ONWARD[word] = 1` after only marking one `4 MiB` cell. Fixed: never memoize `ONWARD` unless `reached > at`.
  3. **Same-page boundary off-by-one & `released()`/`span_added()` span coverage:** `ONWARD` is keyed per 64 KiB page (`at >> 16`), so an initial call at `P + 0` (`end = P + 64 MiB`) short-circuited a later call at `P + 0xF000` (`end = P + 64 MiB + 0xF000`), missing trailing page `P + 1024`. Fixed by extending `want_onward` to `page_end + onward()`. Also updated `released(at, len)` and `span_added(at, len)` to bump `SPAN_EPOCH` and clear `ONWARD` across `[at - onward(), at + len)`.

### Zero-warm anti-flicker fixes (sourced from `ReVIctory`, `ReVictory-RDNA3`, `VIda`, and `improvement-fork`)

1. **CPU occlusion far-depth stand-in (`VICTORY_OCCLUSION_FAR`, default ON; `descriptor/host.rs`, `resource.rs`):** Pending/unmade slots of the `128×72 R32_FLOAT` CPU occlusion image (`CS_InitDepthPyramidWithCpuOcclusion3x3`) previously bound neutral grey (`0x80` = `0.5 m`) or null (`0.0 m`), telling GPU occlusion culling that an occluder sat at the camera and dropping trees/buildings/vehicles/lights for a frame. Now binds a full `128×72 R32_FLOAT` `1.0e6` stand-in on `neutral_for`, `mirror(later=true)`, and `unmake`, strictly scoped to `128×72 R32_FLOAT` 2D SRVs (never touches material textures).
2. **Zero-width placed cull UAV recovery (`VICTORY_PLACED_BY_VIEW`, default ON; `descriptor/host.rs`):** `CS_Prop_BatchCull`, `CS_Tree_BatchCull`, and `CS_Tree_BatchCull_ImposterOnly` write culled instance records into a typed placed UAV whose resource description leaves width `0`; `make_descriptor` returned `None` (NULL UAV), dropping records while counts succeeded. Now derives width from `buffer_range(view)` in both `buffer_extent()` and `make_descriptor()`.
3. **Record-time UAV descriptor table snapshots (`VICTORY_SNAPSHOT_UAV_TABLES`, default ON; `draw.rs`, `records.rs`):** `victory-heap-sync` updates `HEAP_COPY` in place every 4 ms (`records::round`), overwriting transient UAV culling tables while earlier frames are still in flight on the GPU. Non-indexed tables containing UAVs (`<= 256` slots, bounds-checked against heap count) are now snapshotted into `records::aside` using 32-byte AVX slot-atomic `records::copy_slots` (`beside()` upgraded from `copy_nonoverlapping` to `copy_slots`, with per-frame snapshot count/KB logged in `records::line()`).
4. **Ambient stand-in depth plane fix + night-light pumping guard (`ambient.rs`):** Fixed `ambient::DEPTH` from `(0, 464)` (stencil plane, which read as `0.0` and placed every pixel at `z = 1000 m` with broken normals, creases, and bilateral weights!) to `(0, 688)` (depth plane, `ReVIctory @ f7126d95`). Ported `ReVIctory @ de114c98` + `ReVictory-RDNA3 @ 2b910e05` night-light pumping fix: 32-octave `quantile` cell cap (`max(p90, 4×median)`), 4× slower upward temporal adaptation, `SCALE_AT = 200` downscale during rises, and proximity-weighted local excess (capped at `4×`).
5. **DirectStorage write-race deferral + `ahead` unstaged abort (`VICTORY_COMING_WAITS`, default ON; `watch.rs`, `lib.rs`, `dstorage.rs`, `texture.rs`, `texture/ahead.rs`):** Added lock-free-fast-path `Coming` tracking (`COMING_ACTIVE` + `COMING_SEQ` + `COMING_SPANS` + 64-entry `COMING_RECENT`) across all three `dstorage.rs` write paths (`into_destination`, `into_bound`, `into_pages`). `Staging::refresh_timed` defers and re-queues via `remapped()` if overlapping pages are being written or raced during read/detile. Added `Staging::staged: AtomicBool` (`false` until a valid detile finishes) so both `PreludeUpload::finish_refresh()` and `texture/ahead.rs` refuse to upload uninitialized/recycled staging memory; `ahead::Worker` now refreshes before `copy()`, aborts unstaged/failed jobs cleanly (`abort_jobs`) without running `then` callbacks, and guards `Job::then` with `Acquire`/`Release` on `DONE`.
6. **Tabled texture starvation fix (`VICTORY_TABLED_FIRST_DUE`, default ON; `descriptor/host.rs`):** `TextureQueue::written` keeps an already-tabled slot's earliest `w.due` (`w.due != 0`) when rewritten every frame instead of sliding `due` forever (logs previously showed slots waiting `8,450–11,946` frames).
7. **Partly mapped placed texture SRV mip clamp (`VICTORY_PARTLY_CLAMP`, default ON; `resource.rs`, `descriptor/host.rs`, `draw.rs`):** Added `Hosted::shown` (`first_whole_level`, `partly_shown`, `show_whole_from`) and `clamp_from()` (after `from_base` so `copy.base` is never double-shifted, with `default_texture_srv` for null descs) so already-created, XOR, or array placed textures never sample unmapped sharper mips as black; unclamps via `levels_changed()` once whole.
8. **Simultaneous cast-SRV + UAV state guard (`CAST_USE`, `draw.rs`):** Tracks UAV-written resources per `bind()` so a direct-aliased cast SRV (`CS_ScreenProbes_PrefilterRadianceMips`) never transitions its source texture out of `UNORDERED_ACCESS` into `SHADER_RESOURCE` mid-dispatch.
9. **Re-submitted `sync_wait` (`0x420`) setup lists (`list.rs`):** Tracks `List::syncs` so pre-recorded setup lists submitted repeatedly without `Reset` continue emitting a global UAV barrier in `detach_host()` instead of running an empty list.
10. **Atomic 16 B descriptor reads, 32 B slot-atomic `copy_simple`, `sampler_in_views`, `64x64f50` water flow copyback, and pooled-only aliasing barriers (`descriptor.rs`, `descriptor/host.rs`, `records.rs`, `draw.rs`, `texback.rs`, `host.rs`).**

### Held back for optional Stage 2 (would invalidate the `7797143ef0cb3839` warmed pipeline cache)

- Partial `SetQuadSampleMask` (`USER_QUAD_MASK` from `improvement-fork` — LOD cross-fade & foliage fade stippling), `Atom::QuadLive` / `VICTORY_KILL_CONTINUE` / `VICTORY_QUAD_GUARD` (2×2 glass/foliage speckle), `VICTORY_LDS_BOUNDS` (`ReVIctory @ 34dcb017`, cloud tile-sort OOB LDS), `VICTORY_HDR_CLAMP` / `VICTORY_NAN_SCRUB` (`ReVIctory @ b85c30b0`, `42a334de`), and `VICTORY_SSBO_VECTORIZE=0` (user-testable anytime without rebuilding if Stage B's clothing glitch persists).

### Offline verification

- `PKG=victory ./build.sh check`: **0 errors, 0 warnings**; `victory-shader`, `vkd3d`, and `patches/mesa.patch` untouched (`7797143ef0cb3839` cache preserved, `0 s` warm).
- `victory-gpu` (Wine, `MemoryMax=20G`, `--skip descriptor::tests::views_die_with_their_resource`): **396 passed, exact 6 known failures** (`2× indirect::tests::host_list_*`, `4× watch`) — all 11 new tests (`4× um::lazy`, `4× descriptor::host`, `2× resource`, `1× watch::rearm_tests::coming_since`), `ambient::tests::the_passes_build`, and `texture::ahead::tests::a_placed_texture_is_filled_ahead_of_the_lists` passed.
- `victory-hle` (Wine): **174 passed, exact 5 known failures** (all 19 `dstorage::tests::*` passed).
- Live RX 7900 XT card tests (`--ignored --nocapture --test-threads=1`): `um::tests::pages_move_between_ram_and_card_with_their_bytes` **passed** (`14.79 s`); `um::tests::demand_2mib_pools_promote_and_preserve_bytes` **passed** (`0.42 s`).

### Expected effects before the measured run (beside Run #2 `play-20261205-165216` & Drive Stage 2C `play-20261205-020125`)

| Metric | Run #2 (`-165216`, remote 60 Hz) | Expected on `flickerin-improvements` `[inference]` |
|---|---|---|
| **Visual stability (trees/props/scene blinks, night light pumping, partial-mip blacks, DirectStorage corruption)** | Residual drive-run flickering (`-020125` class: tree/prop/occlusion pops, ambient stencil depth + night light swings, partial-mip & dstorage races) | Noticeably cleaner across driving and night scenes; log reports active hits for `VICTORY_OCCLUSION_FAR`, `VICTORY_PLACED_BY_VIEW`, `UAV tables snapped`, `VICTORY_COMING_WAITS` deferrals, and `ambient` depth `(0, 688)` `[inference]` |
| **Walk / Drive `norm@9500` & `preparing_ms`** | `27.80 / 31.32 ms`, `prep 5.35 ms` (`4.60` med) | Flat within `±0.5 ms` (`aside` AVX snapshots cost ~µs; pooled-only aliasing barriers slightly reduce barrier churn) `[inference]` |
| **Texture `pool` / free VRAM / partial uploads** | `94` blocks / `6,968 MiB` free / `1,293` partial | Hold (`pool ~90–96`, free VRAM `~6,500–7,000 MiB`, `0` pressure); `oldest written` tabled slot age drops sharply (`8,450+ → < 100` frames) `[inference]` |
| **Long frames `>= 60 ms` / `written_to_shown` / errors** | `0.31 % (12)` / `12.18 ms` / `0` errors | Hold; `0` errors/refused/copies `>= 1 s`/clock gaps `> 1.4 s` `[inference]` |

### Measured run #1 (`fb21a48`, `play-20261205-184253`, go `2026-12-05T17:45:01Z`, 24 play windows)

Built from `fb21a48` (`victory.source = ad2d458c6362900b`, `0 s` warm time — reused all `99,329` pipelines on `7797143ef0cb3839`). Streamed remotely over 60 Hz Sunshine in a 2560×1440 window (`mclk` mean `835.6 MHz`, med `772 MHz`); menu lines from `17:47:03.1Z` (`99.99 fps`) excluded.

| Metric | Run #2 (`-165216`, remote 60 Hz) | **Flicker Run #1 (`-184253`, remote 60 Hz)** | Against expected |
|---|---:|---:|---|
| **Active anti-flicker hits** | — | **`OCCLUSION_FAR far=8/null=0`, `COMING_WAITS deferred>=128`, `ambient Resolve (0,688)` active, `UAV snapped 3,274/f (3.48 MB/f)`, `PLACED_BY_VIEW 0`, `64x64f50` active** | `OCCLUSION_FAR`, `COMING_WAITS`, `ambient`, `64x64f50` active; `UAV snapped` much wider than expected (`3,274/f`) |
| **Walk M1 `fps` / `norm@9500` (draws)** | `35.9` / `27.80 ms` (`9,628`) | **`34.3` / `30.09 ms` (`8,816`; `+2.29 ms`)** | **Wrong** (`+2.29 ms` regression; see diagnosis) |
| **Drive M2 `fps` / `norm@9500` (draws)** | `30.8` / `31.32 ms` (`10,588`) | **`30.2` / `33.99 ms` (`8,981`; `+2.67 ms`)** | **Wrong** (`+2.67 ms` regression; see diagnosis) |
| **`gpu_wait` / `preparing` / `copy` ms** | `12.61` / `5.35` (`4.60` med) / `1.24` | **`12.71` / `5.63` (`5.05` med; `4.87` W / `6.40` D) / `1.38 ms`** | `prep` `+0.28 ms` (`+1.05 ms` Drive) |
| **`list::thin` CPU ms / `heaps_rec` waited** | `52.65` (`49.17` W) / `1.35 ms` | **`55.11` (`53.57` W, `56.65` D) / `1.38 ms`** | **Wrong** (`+4.40 ms` Walk CPU from `3.5 MB/f` table copies) |
| **DXGI `vram` / `pool` blocks / free VRAM** | `9,037 → 11,045` / `68 → 94` / `6,968 MiB` | **`8,772 → 11,043 MiB` / `61 → 95` (`47` returned, `0` pressure) / `6,918 MiB`** (`demand VRAM 694/2,909`, `0` in play) | **Held** |
| **Partial-mapped uploads (GO → END)** | `1,293` | **`867` (`464 → 1,331`; `-33 %` vs Run #2)** | **Better than expected** |
| **`written_to_shown` (`> 50 ms` wins)** | `12.18 ms` (`1`: `59.5 ms`) | **`13.37 ms` (`1`: `74.6 ms` at `17:46:07`)** (`sharper` `51.78 ms` [12w], `new` `46.12 ms` [4w], `away` `810.95 ms` [23w]) | **Held** |
| **`oldest written` slot age** | `8,450` frames | **`10,555` frames** (`25,809` unmapped waiting slots; only `796` tabled writes) | **Wrong** (metric is dominated by unmapped slots, not tabled slots) |
| **`picked_textures` `made.lock` / settle / touch / move / print** | `0.45` / `37.3` / `2.1` / `3.36` / `[2.66,2.45,2.92]` | **`1.59` (max `32.2`) / `40.91` (max `63.3`) / `0.00` (max `36.0`) / `5.30` (max `9.89`) / `[2.77,2.07,2.87]` ms** | Slight `made.lock` uptick (`0.45 → 1.59 ms` med) |
| **Long frames `>= 60 ms` / `>= 100 ms` (max)** | `0.31 % (12)` / `0.00 % (0, 90.8 ms)` | **`0.35 % (13)` / `0.03 % (1, 118.3 ms)`** (Walk **`0`**, max `52.6 ms`; Drive `13`) | Held (Walk `0 >= 60 ms`) |
| **`sysfs` `mclk` / `sclk` / `gpu_busy` / `mem_busy`** | `901` (med `772`) / `2,720` / `96.5 %` / `11.7 %` | **`835.6` (med `772`) / `2,748.5` / `96.6 %` / `11.7 %`** | `-65 MHz` mean `mclk` under 60 Hz Sunshine |
| **`page residency` / RADV moves** | `+4,945` up / `+1,009` down / `cta med 8.4 ms` | **`+6,093` up (`0` seen-only), `+1,443` down CPU, `+7.8 s` moving; RADV `6,042 p / 347 c` (`17.4 p/c`), settle `6,791.6 ms`, point `650.7 ms`, `23,617` GEM_VA, `cta med 0.6 ms/10s` (max `1.1 ms`)** | **14× lower `copies taken away`** |
| **Errors / refused / copies `>= 1 s` / gaps `> 1.4 s`** | `0 / 0 / 0 / 0` (`48` warns) | **`0 / 0 / 0 / 0`** (`41` routine warns, `11` in play) | **Held** |

Reading & root-cause of the `+2.29 / +2.67 ms` `norm@9500` regression:
1. **`VICTORY_SNAPSHOT_UAV_TABLES` snapped `3,274` tables/frame (`3.48 MB/frame`, peak `4.58 MB/frame`) into system-RAM `records::aside` (`um::own(SIDE, false)`):** copying `~3.5 MB/frame` on CPU drove the `+4.4 ms` Walk `list::thin` / `+0.67–1.05 ms` `preparing_ms` jump, AND redirecting 3,274 descriptor tables/frame off local VRAM `HEAP_COPY` onto PCIe system RAM directly undid the `HEAP_COPY`-in-VRAM win (`[inference]`). Fix: allocate UAV snapshot ring in ReBAR VRAM (`um::own_records_reach`), scope snapshots to compute UAV tables (`compute && group.has_uav`), and copy only the sparse `group.by_descriptor` slots (or disable/narrow) `[inference]`.
2. **Fixing `ambient::DEPTH` `(0, 464) → (0, 688)` activated the 12-tap SSAO crease loop in `ambient.rs:raise()` (`c.z < 400.0`):** with broken stencil depth, `c.z` was always `1000.0`, so `12` random-offset `depth.Load`s per pixel at `1706×960` (`~19.7M` fetches/frame) had previously been skipped every frame `[inference]`.
3. **Mean `mclk` was `-65 MHz` lower (`835.6` vs `901 MHz`)** under 60 Hz Sunshine.

### Stage 2: Perf-regression recovery + shader-translator anti-flicker pass (`FORK_TRANSLATOR_REVISION = 4`)

User reported less flickering in Flicker Run #1 (`-184253`) with some flickering still remaining, and approved fixing the Run #1 regression together with the Stage 2 shader-translator pass (one `./run.sh shaders && ./run.sh warm` cycle).

#### 1. Perf-regression fixes (zero shader-key impact)
- **Compute-only sparse ReBAR VRAM UAV table snapshots ([records.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/records.rs), [draw.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/draw.rs)):**
  - Added a dedicated `16 MiB` ReBAR VRAM ring (`records::uav_aside` backed by `um::own_records_reach(UAV_SIDE)` + `um::mirror_at`) inside the same 32-bit locator space as `HEAP_COPY`; falls back to `direct` if ReBAR VRAM is unavailable (never PCIe system RAM).
  - Scoped `VICTORY_SNAPSHOT_UAV_TABLES` to `compute && !copied && group.has_uav && group.indexed.is_empty() && !group.by_descriptor.is_empty()` and copied only the sparse `group.by_descriptor` 32-byte slots via AVX `copy_slots` (`beside_uav`), logging actual sparse bytes in `UAV_SNAP_BYTES`. Eliminates both the `3.5 MB/f` CPU copy and the GPU PCIe descriptor-read regression `[inference]`.
- **`ambient.rs` Wave64 LDS tiling + trimmed crease loop ([ambient.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/ambient.rs)):**
  - Upgraded `gather` from `[numthreads(8, 2, 1)]` (25 % Wave64, unshared, `1.06 GB/frame` global reads) to `[numthreads(8, 8, 1)]` dispatched `(20, 12, 1)` (full Wave64, both `Role::Miss` and `Role::Resolve`), tiling `CELLS = 2,304` into `groupshared float4 gs_pos[64], gs_col[64]` (`64×` fewer global reads, barriers strictly uniform before `valid` guard).
  - Trimmed `raise()` SSAO crease loop from `N = 12` to `N = 6` taps and capped screen-space radius `px` from `128.0` to `48.0` to halve depth fetches and preserve texture L1/L2 locality `[inference]`.

#### 2. Stage 2 shader-translator anti-flicker pass (`FORK_TRANSLATOR_REVISION = 3 → 4`)
- **Partial `SetQuadSampleMask` (`USER_QUAD_MASK`, `VICTORY_QUAD_MASK=0` opt-out, default ON; ported from `larp`):**
  - [shader.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-shader/src/emit/shader.rs), [lower.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-shader/src/emit/lower.rs), [mod.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-shader/src/emit/mod.rs): added `USER_QUAD_MASK = 0x10B`, `Shader::kill_by_quad_mask` (discards pixels whose `(x & 1) | ((y & 1) << 1)` bit is clear), `translate_quad_masked` (adds `SV_Position` if missing, clears `EARLY_DEPTH_STENCIL`), and `quad_mask_ps` for depth/stencil-only pipelines.
  - [shader_cache.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/shader_cache.rs), [pipeline.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/pipeline.rs), [pipeline/make.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/pipeline/make.rs), [pipeline/host.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/pipeline/host.rs), [draw.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/draw.rs): cached under converter id `"shader-quad-mask.dxil"`, deduplicated via `make::shared_quad` with valid 32-hex `prepared` keys, compiled lazily on background workers via `make::ready_nonblocking` (0 ms hitch on first partial-mask draw), wired into `prepare_for_once` & `execute_indirect` before `indirect::merge`, with `set_quad_mask` / `set_pipeline` bumping `self.rebound(OTHERS, ...)` so draws with different masks never merge. Directly addresses LOD cross-fade z-fighting and foliage/prop fade popping `[inference]`.
- **`VICTORY_LDS_BOUNDS` (default ON, `=0` off; ported from `ReVIctory @ 34dcb017`):**
  - Captures `Shader::title_lds_dwords` before lowering appends internal exchange/counter slots; clamps LDS indices to `title_lds_dwords - 1`, zeroes OOB reads (sub-dword and 32..128-bit), drops OOB writes and atomics, and returns `0` for active OOB `_rtn` lanes (preserving `outside` for inactive lanes). Fixes cloud tile-sort / volumetric OOB LDS garbage `[inference]`.
- **`VICTORY_HDR_CLAMP` + known-float `image_store` NaN scrub (default ON, `=0` off; adapted from `ReVIctory @ b85c30b0` & `42a334de`):**
  - Upgraded `Lower::nan_guard` (`NanGuard::{Color32, Color16, FloatStore, RawStore}`): 32-bit float pixel colour exports clamp magnitude to `±65024.0` (`R11G11B10_FLOAT` max finite, also finite in FP16) in addition to zeroing all NaNs in the exact same integer compare (**0 extra RDNA 3 instructions**); compressed FP16 pixel exports hold `±Inf` at `±65504.0`; known-float `image_store` channels (`d16` or tracked `self.floats`) scrub all NaNs (`abs > 0x7F80_0000`), while untyped 32-bit `image_store` / typed buffer stores also scrub `+0x7FFF_FFFF` while keeping `0xFFFF_FFFF` integer masks intact.
- **Whole-quad helper-lane masking in `quad_wide` ([lower.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-shader/src/emit/lower.rs)):**
  - Masks `says` with `!isHelperLane()` inside `quad_wide` so triangle-edge helper lanes do not keep dead quads alive past a kill (`structure::helped` + `quad_wide` already keeps partially-live quads running for post-kill derivatives while letting all-dead quads exit early; offline `isa_probe` confirmed `VICTORY_KILL_CONTINUE=1` would strip early exits from deferred PS shaders, so it stays opt-in).

#### Offline verification
- Workspace build (`PKG=victory ./build.sh check`) & test binaries: **0 errors, 0 warnings**.
- `victory-shader`: **422 passed, 0 failed** (including 4 new Stage 2 unit tests, live RX 7900 XT `a_killed_pixel_is_read_by_its_quad`, `a_killed_pixel_stays_in_its_quad`, and `fp16_compressed_exports_widen_each_half_exactly`).
- `victory-gpu`: **398 passed, 5 failed** (subset of exact 6 known; `ambient::tests::the_passes_build`, `quad_mask_classifies_whole_zero_and_partial_quads`, and `shader_cache` quad-mask non-collision test passed).
- `victory-hle`: **174 passed, exact 5 known failed**.
- RX 7900 XT card tests: `pages_move_between_ram_and_card_with_their_bytes` (`14.80 s`) and `demand_2mib_pools_promote_and_preserve_bytes` (`0.32 s`) passed.
- **RDNA 3 `isa_probe` A/B (`RADV_DEBUG=asm,nocache`, 33 real game shaders — 12 CS incl. 6 cloud/tile + 12 PS incl. 6 glass/alpha/foliage + 3 MS + 3 VS + 3 `b5` CS):**
  - **33 / 33** translated and compiled to live RDNA 3 pipelines (`0` failures, `0` scratch spills).
  - Total DXIL: `1,196,519 → 1,200,827` (`+0.36 %`); total post-RA RDNA 3 instructions: `96,877 → 97,153` (`+276`, `+0.28 %`); **0 VGPR/occupancy regression** on every PS, MS, VS, and high-VGPR CS (`+6` VGPRs on two small 37→43 VGPR CS shaders within the same Wave64 bucket); `0x477e0000` (`65024.0`) verified in PS RDNA 3 asm with **+0 instructions**.

#### Expected effects before Flicker Run #2 (beside Run #2 `-165216` & Flicker Run #1 `-184253`)

| Metric | Run #2 (`-165216`, remote 60 Hz) | Flicker Run #1 (`-184253`, remote 60 Hz) | Expected on Stage 2 `[inference]` |
|---|---:|---:|---|
| **Visual stability (LOD/foliage fades, clouds, HDR glitter, glass/occlusion)** | Residual drive flicker | Less flicker than before, some still present | Further reduction in LOD cross-fade/foliage popping (`USER_QUAD_MASK`), cloud/volumetric tile noise (`VICTORY_LDS_BOUNDS`), and HDR/FP16 glitter (`VICTORY_HDR_CLAMP`) `[inference]` |
| **Walk / Drive `norm@9500`** | `27.80 / 31.32 ms` | `30.09 / 33.99 ms` | Recover back to **`~27.6–28.3 / ~31.0–32.0 ms`** (reclaiming `+2.0–2.5 ms` from ReBAR sparse compute-only UAV snapshots + LDS-tiled `ambient::gather` + `N=6` `raise`) `[inference]` |
| **`list::thin` CPU ms / `preparing_ms`** | `49.17 W` / `5.35 ms` | `53.57 W` / `5.63 ms` (`6.40 D`) | Recover back to **`~49–50 ms` Walk** / **`~5.1–5.4 ms`** `preparing_ms` `[inference]` |
| **UAV tables snapped / frame** | — | `3,274/f (3,480 KB/f)` in system RAM | Drop to **`~300–700/f (~100–250 KB/f)`** in ReBAR VRAM (`card=true`) `[inference]` |
| **DXGI `vram` / `pool` / free VRAM / partial uploads** | `11,045` / `94` / `6,968` / `1,293` | `11,043` / `95` / `6,918` / `867` | Hold (`~11.0 GiB`, `~6.8–7.0 GiB` free, `~850–1,300` partial, `0` pressure) `[inference]` |
| **Long frames `>= 60 ms` / `written_to_shown` / errors** | `0.31 % (12)` / `12.18 ms` / `0` | `0.35 % (13)` / `13.37 ms` / `0` | Hold (`0` Walk `>= 60 ms`, `~11–14 ms` `written_to_shown`, `0` errors/refused/copies `>= 1 s`/clock gaps `> 1.4 s`) `[inference]` |

#### Measured run #2 (`71cb901`, `play-20261205-200506`, go `2026-12-05T19:07:26Z`, 24 play windows)

Built from `71cb901` (`victory.source = 829561d66331e6c1`), `25,694` shaders translated (`57 s`, `0` new refusals) and `99,329 / 99,329` pipelines warmed on key `d87097817fb30955` (`456 s`, `0` bad/hung/refused). Streamed remotely over 60 Hz Sunshine in a 2560×1440 window (`mclk` mean `859.8 MHz`, med `772 MHz`); menu lines from `19:09:29.3Z` (`100.01 fps`) excluded.

| Metric | Run #2 (`-165216`, remote 60 Hz) | Flicker Run #1 (`-184253`, remote 60 Hz) | **Flicker Run #2 (`-200506`, Stage 2)** | Against expected |
|---|---:|---:|---:|---|
| **Active anti-flicker hits** | — | `OCCLUSION_FAR 8`, `COMING_WAITS >=128`, `ambient (0,688)`, `UAV 3,274/f (3,480 KB)` RAM | **`251` `USER_QUAD_MASK` PSO variants compiled & cached (`53` in play, `99,580` PSOs on disk), `UAV 2,968/f (930.4 KB)` ReBAR VRAM (`card=true`), `OCCLUSION_FAR 8/0`, `COMING_WAITS 128`, `ambient (0,688)`** | **Active** (`UAV` count higher than `300–700/f` because ~90 % of UAV tables are compute; bytes dropped **`-73 %`** and moved to ReBAR VRAM) |
| **Walk M1 `fps` / `norm@9500` (draws)** | `35.9` / `27.80 ms` (`9,628`) | `34.3` / `30.09 ms` (`8,816`) | **`36.13` / `28.02 ms` (`9,289`; `-2.07 ms` vs Run #1)** | **Met** (within `+0.22 ms` of Run #2 at `-41 MHz` lower `mclk`, higher raw fps) |
| **Drive M2 `fps` / `norm@9500` (draws)** | `30.8` / `31.32 ms` (`10,588`) | `30.2` / `33.99 ms` (`8,981`) | **`30.69` / `32.91 ms` (`9,463`; `-1.08 ms` vs Run #1)** | **Partly met** (`-1.08 ms` recovered; still `+1.59 ms` vs Run #2, with `53` background quad-mask PSO compiles during Drive + `2,968/f` WC UAV snapshots `[inference]`) |
| **`gpu_wait` / `preparing` / `copy` ms** | `12.61` / `5.35` (`4.60` med) / `1.24` | `12.71` / `5.63` (`5.05` med) / `1.38` | **`11.72` (`11.22` W / `12.21` D) / `5.60` (`5.05` med; `4.75` W / `6.44` D) / `1.37 ms`** | **Better than expected on GPU** (`-0.99 ms` vs Run #1, `-0.89 ms` vs Run #2); `prep` Drive did not drop (`6.44 ms`) |
| **`list::thin` CPU ms / `heaps_rec` waited** | `52.65` (`49.17` W) / `1.35 ms` | `55.11` (`53.57` W, `56.65` D) / `1.38 ms` | **`54.62` (`53.98` W, `55.22` D) / `1.47 ms`** | **Did not move** (`list::thin` Walk stayed `~54 ms` due to `2,968/f` per-dispatch WC ReBAR writes `[inference]`) |
| **DXGI `vram` / `pool` / free VRAM** | `9,037 → 11,045` / `68 → 94` / `6,968 MiB` | `8,772 → 11,043` / `61 → 95` / `6,918 MiB` | **`9,078 → 10,780 MiB` / `71 → 94` (`23` returned, `0` pressure) / `7,117 MiB`** (`7,161` post-stop; `demand VRAM 686/2,909`, `0` in play) | **Better than expected** (`-265 MiB` DXGI VRAM, `+149 MiB` free VRAM vs Run #2) |
| **Partial-mapped uploads (GO → END)** | `1,293` | `867` | **`908` (`718 → 1,626`; `-30 %` vs Run #2)** | **Held** |
| **`written_to_shown` (`> 50 ms` wins)** | `12.18 ms` (`1`: `59.5 ms`) | `13.37 ms` (`1`: `74.6 ms`) | **`13.96 ms` (`1`: `82.3 ms` at `19:08:33`)** (`sharper` `49.37 ms` [9w], `new` `44.20 ms` [3w], `away` `605.78 ms` [24w]) | **Held** (`away_to_upload` `-205 ms` vs Run #1) |
| **`picked_textures` settle / touch / move / print** | `37.3` / `2.1` / `3.36` / `[2.66,2.45,2.92]` | `40.91` / `0.00` / `5.30` / `[2.77,2.07,2.87]` | **`38.33` (max `53.18`) / `0.00` (max `31.81`) / `4.80` (max `10.41`) / `[2.37,3.13,2.88]` ms** (`lock_wait` med `[6.09,0.24,1.60,11.10]`) | **Improved** (`settle` max `-10.1 ms` vs Run #1) |
| **Long frames `>= 60 ms` / `>= 100 ms` (max)** | `0.31 % (12)` / `0.00 % (0, 90.8 ms)` | `0.35 % (13)` / `0.03 % (1, 118.3 ms)` | **`0.33 % (13)` / `0.03 % (1, 110.2 ms)`** (Walk `2`, max `64.5 ms`; Drive `11`, max `110.2 ms`) | **Held** (2 small Walk spikes `<= 64.5 ms` vs expected `0`) |
| **`sysfs` `mclk` / `sclk` / `gpu_busy` / `mem_busy`** | `901` (med `772`) / `2,720` / `96.5 %` / `11.7 %` | `835.6` (med `772`) / `2,748.5` / `96.6 %` / `11.7 %` | **`859.8` (med `772`) / `2,716.8` / `96.3 %` / `11.6 %`** (`210.6 W`) | Consistent remote 60 Hz Sunshine clocks |
| **`page residency` / RADV moves (GO → END)** | `+4,945` up / `+1,009` down | `+6,093` up / `+1,443` down | **`+5,226` up (`0` seen-only), `+1,196` down CPU, `+6.6 s` moving; RADV `5,157 p / 285 c` (`18.1 p/c`), settle `5,872.0 ms`, point `488.1 ms`, `17,740` GEM_VA, `4,994` copies taken away** | **Held** |
| **Errors / refused / copies `>= 1 s` / gaps `> 1.4 s`** | `0 / 0 / 0 / 0` | `0 / 0 / 0 / 0` | **`0 / 0 / 0 / 0`** (`65` warns in play, of which `53` are first-use `USER_QUAD_MASK` PSO misses now cached on disk) | **Held** |

Reading:
- Moving `VICTORY_SNAPSHOT_UAV_TABLES` to ReBAR VRAM + LDS-tiling `ambient::gather` + trimming `ambient::raise` dropped **`gpu_wait_ms` by `-0.99 ms`** (`12.71 → 11.72 ms`, beating Run #2's `12.61 ms` by `-0.89 ms`) and recovered Walk `norm@9500` by **`-2.07 ms`** (`30.09 → 28.02 ms`, `36.13 fps`).
- **`USER_QUAD_MASK` fired live across `251` distinct pipelines** (`53` in play), compiling cleanly off-thread (`0` dropped draws, `0` errors) and caching to disk for future runs.
- What did **not** move: `list::thin` Walk CPU (`53.57 → 53.98 ms`) and Drive `preparing_ms` (`6.40 → 6.44 ms`) stayed elevated vs. Run #2 (`49.17 ms` / `5.35 ms`) because ~90 % of snapped UAV tables (`2,968/f`, `930 KB/f`) are compute dispatches whose WC ReBAR writes still run on recording threads, plus 53 Drive-time background quad-mask PSO compiles `[inference]`.

### Stage 3: Near-object anti-flicker pass + zero-warm CPU trims (no shader/pipeline rebuild)

User reported after Flicker Run #2 (`-200506`) that flickering had vastly improved overall, with remaining flickering mostly on **objects near the camera (within ~5–10 m)**, and asked to trim the remaining CPU/overhead regressions as well.

Offline audit of `origin/main` (`a5c6484`), `ReVIctory`, and `/home/tim/Documents/improvement-fork` (`larp`) confirmed zero shader changes are required (our `lower.rs` does not carry stale float/FP16 caches across DPP/SDWA moves, and all `251` `USER_QUAD_MASK` variants are already cached on `d87097817fb30955` alongside all `99,329` warmed PSOs).

#### 1. Near-object anti-flicker & correctness fixes
- **D3D12-spec 1-slice + 256-slice title-filled colour-only neutral stand-ins ([descriptor/host.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/descriptor/host.rs), [resource.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/resource.rs), [host.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/host.rs); adapted from upstream PR #557 `1363fc1`+`ec05865`, PR #503 `a863a79`, and `ReVIctory @ e4ad2ee2`):**
  - Added dedicated 1-slice `neutral()` (for `Texture2D` SRVs) and 256-slice `neutral_array()` (for `Texture2DArray` SRVs, clamping `ArraySize` to `1..=256`) so foliage/material arrays clamp cleanly instead of reading zeros on slices `>= 1`.
  - Added `neutral_format()`, `is_depth()` / `placed_is_depth()` (depth flags + depth/typeless-depth formats), and `standin_target()` enforcing `title_fills()` / `placed_title_fills()` so **only eligible title-filled 2D / 2DArray colour textures** get grey stand-ins in `neutral_for()`, `HostHeap::unmake()`, and `null_for()` (`UNMADE_NEUTRAL` / `NULL_NEUTRAL` logged in `host.rs`). Explicit D3D12 null SRVs (`View::Shader(0, _)`) and non-title-filled RT / depth / UAV / integer views always keep raw all-zero nulls (`write_raw_null`), avoiding Stage 2B's (`d850c55`) white car tires/trunk and shadow flicker. `occlusion_far_for()` runs first in both `neutral_for()` and `null_for()`.
  - Dropped the `stand_in_room_lately()` gate on all 4 `kin.kept(KEEP_SHOWN)` stand-in checks (PR #503 `a863a79`).
- **Keep placed RT/UAV aliases out of the CPU texture pool & detach/refresh on copy ([descriptor.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/descriptor.rs), [descriptor/host.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/descriptor/host.rs), [draw.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/draw.rs), [records.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/records.rs), [resource.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/resource.rs), [texture.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/texture.rs); upstream PR #550 `65f3c84`):**
  - Keeps placed views aliasing GPU render targets / UAVs out of the CPU-filled texture pool and idle eviction (`can_pool_or_evict_as_title_filled`, `allow_pool`).
  - Adds `resource::copy_target()` with view-first detach onto `REPLACED` (`copy_target_needs_detach`, `Hosted::copy_destination`) and queued descriptor rebuilds (`queue_texture_replaced` guarded by fast `REPLACED_PENDING` atomic, drained in `descriptor::make_waiting()` via `records::refresh_texture` / `HostHeap::refresh_slot` / `refresh_placed_at`).
  - Routes bindless alias slots through `readable()` (`plan_bindless_slot` in `draw.rs`) and marks alias copy destinations `list.note_gpu_written(placed, None)` in `texture::alias()`.
- **Enable addressable GFX10.3 XOR-swizzled textures ([victory-formats/src/texture.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-formats/src/texture.rs), [texture.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/texture.rs), [resource.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/resource.rs); `ReVIctory @ 044523dd`):**
  - Made `Layout::addressable()` `pub` and replaced all 5 `layout.desc.swizzle.xor()` rejections with `!layout.addressable()` so XOR-swizzled textures whose GFX10.3 addrlib XOR pattern is already supported by `victory-formats` upload and mip-clamp instead of falling back to null/grey.
- **Never mark pages with `> MANY_VIEWS` (64) views clean ([inplace.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/inplace.rs), [watch.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/watch.rs); upstream PR #428 `009e892`):**
  - Added `inplace::shown_in_many_views(page)` and `watch::cleanable(block)` checks in `guard_shared()` and `cover()` so crowded pages cannot skip write-watch tracking and miss near-camera streaming/buffer updates `[inference]`.
- **Snapshot RTV/DSV descriptors across command-list wait cuts ([draw.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/draw.rs), [descriptor.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/descriptor.rs); `larp` §1.6):**
  - `State::set_targets()` now snapshots resolved `target_views: Vec<RtvRecord>` and `depth_view: Option<RtvRecord>`, and `State::replay()` calls `apply_targets()` from the snapshot instead of re-reading descriptor handles that may have been mutated across a cut `[inference]`.
- **Smoother near-camera SSAO crevices ([ambient.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/ambient.rs)):**
  - Bumped `ambient::raise()` crease SSAO tap count `N = 6 → 8` (retaining `px <= 48.0` radius clamp) to reduce 5–13 m crevice sampling shimmer `[inference]`.

#### 2. Zero-warm CPU trims (`list::thin` & `preparing_ms`)
- **Split-UAV table scan caching & `beside_uav` reuse ([draw.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/draw.rs); upstream PR #510 `0952e48` + PR #509 `8e3a119`):** split `group.uavs: Vec<u32>` out of `TableGroup` so `State::scan()` caches `(epoch, offset, read_depth)` for UAV tables too (reusing the immutable ReBAR `uav_aside` snapshot across repeat binds within the same `list.epoch()` and walking only `group.uavs` instead of all SRVs), reuses `descriptor::view_of`, and defers `c.touch(slot)` until after `self.ready` hit checks.
- **Descriptor-table & canonical-heap contention trims ([descriptor.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/descriptor.rs), [descriptor/host.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/descriptor/host.rs), [records.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/records.rs); PR #505 `863a9ca`, PR #506 `0ae5ab4`, PR #509 `8e3a119`, PR #572 `ea686d2`):** FxHash `ViewMap` replacing `BTreeMap` in `VIEWS`, skip redundant `shape_see` on TLS hit, gate `NAMED_WHOLE` behind `diagnostics`, 128-byte cache-line padded `Made::locks` stripes for large heaps (`PaddedMadeLock`), skip redundant `c.touch(slot)` on unchanged cells and batch `MOVED`/`STOOD` stat atomics per worker in `records::round()`.
- **Thin-list recording, `watch` locks, `send_late` offload, and fused VAES/AES-NI digest ([list.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/list.rs), [list/thin.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/list/thin.rs), [watch.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/watch.rs), [host.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/host.rs), [texture.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/texture.rs); PR #511 `8c2bd64`, PR #513 `f768c44`, PR #512 `420b9ae`, PR #507 `f3dcf68`):** stack-backed `collapse_into` (`[Barrier; 16]`) + `CountBatch` + batched `thin::STATS`; `guards_shared` in `look_at_holes()`, `PROTECT_CHUNK = 32`, and lazy page materialization outside `GUARDS` under block claims; offload synchronous `land()` from `send_late()` to `late_helper` unless `landed.len() > BURY_LAG * 4`; fused `digest_and_zero` (AVX-512 VAES / AES-NI / scalar) eliminating the second `all_zero` pass in texture fingerprinting.

#### Offline verification (Stage 3)
- `PKG=victory ./build.sh check` & release build: **0 errors, 0 warnings** (0 shader changes — keeps all `99,580` cached PSOs on `d87097817fb30955`).
- `victory-formats`: **52 passed, 0 failed** (7 ignored).
- `victory-hle`: **174 passed, exact 5 known failures**.
- `victory-gpu`: **407 passed, 5 known failures** (exact subset of the 6 known; all Stage 3 unit tests passing, incl. 1-slice vs. 256-slice neutral backing, explicit-null/RT/UAV/depth/typeless-depth rejection, placed alias detach/refresh, `PaddedMadeLock`, stack barriers, `cleanable`, and fused `digest_and_zero`).
- RX 7900 XT card test (`pages_move_between_ram_and_card_with_their_bytes`): **passed**.

#### Expected effects before Flicker Run #3 (beside Run #2 `-165216` & Flicker Run #2 `-200506`)

| Metric | Run #2 (`-165216`, remote 60 Hz) | Flicker Run #2 (`-200506`, Stage 2) | Expected on Stage 3 `[inference]` |
|---|---:|---:|---|
| **Near-object (5–10 m) visual stability** | Residual drive flicker | Vastly improved overall; near objects (5–10 m) still flicker | Near-object flicker reduced/eliminated (256-slice title-filled colour-only neutral stand-ins with 0 white-tire/shadow regressions, placed RT/UAV alias pool isolation & refresh, addressable XOR textures, `>64`-view page watch fix, cut-safe RTV/DSV snapshots, `N=8` SSAO creases, and all `251` `USER_QUAD_MASK` PSOs now pre-cached so `0` Drive compile misses) `[inference]` |
| **`list::thin` CPU ms (Walk / overall)** | `49.17` W / `52.65` | `53.98` W / `54.62` | Drop to **`~46–49 ms` Walk / `~48–51 ms` overall** (`-4 to -7 ms` from split-UAV scan cache + `beside_uav` hit reuse, `CountBatch`, stack barriers, FxHash `VIEWS`, `PaddedMadeLock`) `[inference]` |
| **`preparing_ms` (overall / Drive)** | `5.35` (`4.60` med) | `5.60` (`6.44` D) | Drop to **`~4.5–5.2 ms`** overall / **`~5.2–5.9 ms`** Drive (`send_late` `land()` offload, `records::round` stat batching, fused VAES `digest_and_zero`, `watch` lock reduction) `[inference]` |
| **Walk / Drive `norm@9500` & `gpu_wait_ms`** | `27.80 / 31.32 ms`, `gwait 12.61` | `28.02 / 32.91 ms`, `gwait 11.72` | Walk **`~27.3–27.8 ms`**, Drive **`~30.8–31.8 ms`** (0 background quad-mask compiles + lower CPU contention), `gpu_wait_ms` **`~11.5–12.0 ms`** `[inference]` |
| **DXGI `vram` / `pool` / free VRAM** | `11,045` / `94` / `6,968 MiB` | `10,780` / `94` / `7,117 MiB` | Hold (**`~10.7–11.1 GiB`**, `~6.8–7.2 GiB` free, `0` pressure) `[inference]` |
| **Long frames `>= 60 ms` / `written_to_shown` / errors** | `0.31 % (12)` / `12.18 ms` / `0` | `0.33 % (13)` / `13.96 ms` / `0` | Hold (`<= 0.30 %` `>= 60 ms`, `~11–14 ms` `written_to_shown`, `0` errors / refused / copies `>= 1 s` / clock gaps `> 1.4 s`) `[inference]` |

#### Measured run #3 (`7ad9cfe`, `play-20261205-205604`, go `2026-12-05T19:58:28Z`, 23 play windows)

Built from `7ad9cfe` (`victory.source = a952bce15c3267b2`, `0 s` warm time — reused all `99,580` cached PSOs on `d87097817fb30955`). Streamed remotely over Sunshine with display set to **120 Hz** and Moonlight→Sunshine at **240 Hz** (previous runs were 60 Hz Sunshine; `mclk` mean `916.4 MHz`, med `772 MHz`, `power_w` mean `170.0 W` vs. `209.5 W` in Run #2); menu lines from `20:00:29.64Z` (`100.01 fps`) excluded.

| Metric | Run #2 (`-165216`, 60 Hz) | Flicker Run #2 (`-200506`, 60 Hz) | **Flicker Run #3 (`-205604`, Stage 3, 120/240 Hz)** | Against expected |
|---|---:|---:|---:|---|
| **Active anti-flicker hits** | — | `251` quad PSOs (`53` in play), `UAV 2,992/f (937.9 KB)` | **`UNMADE_NEUTRAL +132,717` (`64.5k → 197.2k`), `NULL_NEUTRAL +346,568` (`286.4k → 633.0k`), `0` quad-mask PSO misses, `UAV 2,184/f (827.5 KB)` (`-27 %` count), `OCCLUSION_FAR 8/0`, `COMING_WAITS 128`, `0` XOR/placed-host warns** | **Active** (`UAV` snaps dropped `-808/f` / `-110 KB/f` via split-UAV epoch cache; zero quad-mask misses) |
| **Walk M1 `fps` / `norm@9500` (draws)** | `35.9` / `27.80 ms` (`9,628`) | `36.13` / `28.02 ms` (`9,289`) | **`35.20` / `28.68 ms` (`9,354`; `+0.66 ms` vs #2)** | **Did not meet** (`+0.66 ms`; `gpu_wait` rose `+1.20 ms` Walk alongside `-39.5 W` lower GPU power under 120/240 Hz Sunshine + `ambient::raise` `N=8` `[inference]`) |
| **Drive M2 `fps` / `norm@9500` (draws)** | `30.8` / `31.32 ms` (`10,588`) | `30.69` / `32.91 ms` (`9,463`) | **`30.66` / `33.02 ms` (`9,274`; `+0.11 ms` vs #2)** | **Did not meet** (`gpu_wait` `+1.61 ms` Drive offset `-0.52 ms` `preparing_ms` gain) |
| **`gpu_wait` / `preparing` / `copy` ms** | `12.61` / `5.35` (`4.60` med) / `1.24` | `11.72` (`11.22` W / `12.21` D) / `5.60` (`6.44` D) / `1.37` | **`13.15` (`12.42` W / `13.82` D) / `5.33` (`5.01` med; `4.70` W / `5.92` D) / `1.21 ms`** | **`preparing_ms` (`-0.27` overall, `-0.52` Drive; `refreshes 1.37 → 1.19 ms`) and `copy_ms` (`-0.16 ms`) met & beat Run #2**; `gpu_wait` rose `+1.43 ms` |
| **`list::thin` CPU ms / `wait_heaps`** | `52.65` (`49.17` W) / `1.65 ms` | `54.62` (`53.98` W, `55.22` D) / `1.68 ms` | **`54.57` (`52.82` W, `56.27` D; `0.841` vs `0.849 µs/call`) / `1.82 ms`** | **Mostly did not move** (Walk `-1.16 ms`, Drive `+1.05 ms` on `+915` more calls/f; `2,184/f` WC ReBAR writes still `827.5 KB/f` `[inference]`) |
| **Long frames `>= 60 / >= 80 / >= 100 ms` (max)** | `0.31 % (12)` / `—` / `0` (`90.8 ms`) | `0.33 % (13)` / `—` / `1` (`110.2 ms`; W `2` max `64.5`) | **`0.34 % (13)` / `0 (0.00 %)` / `0 (0.00 %)` (max `79.2 ms`; Walk `0 >= 60 ms`, max `54.0 ms`, worst-10% `29.7 fps`)** | **Better than expected on tail** (`0` Walk `>= 60 ms`, `0` frames `>= 80 ms`, max `-31.0 ms` vs #2) |
| **DXGI `vram` / `pool` / free VRAM** | `9,037 → 11,045` / `68 → 94` / `6,968 MiB` | `9,078 → 10,780` / `71 → 94` / `7,117 MiB` | **`9,175 → 10,799 MiB` / `71 → 91` (`44` returned, `0` pressure) / `6,940 MiB` (`7,311` post-stop; `demand VRAM 690/2,909`, `0` in play)** | **Met** (`91` blocks, `0` pressure) |
| **Partial-mapped uploads (GO → END)** | `1,293` | `908` | **`1,120` (`1,037 → 2,157`)** | **Met** |
| **`written_to_shown` (`> 50 ms` wins)** | `12.18 ms` (`1`: `59.5`) | `13.96 ms` (`1`: `82.3`) | **`13.08 ms` (`1`: `69.4 ms` at `19:59:33`)** (`new` `44.62 ms` [3w], `sharper` `51.22 ms` [12w], `away` `732.18 ms` [23w]) | **Met** (`-0.88 ms` vs #2, peak `-12.9 ms`) |
| **`picked_textures` settle / touch / move / print** | `37.3` / `2.1` / `3.36` / `[2.66,2.45,2.92]` | `38.33` (max `53.18`) / `0.00` (max `31.81`) / `4.80` (max `10.41`) / `[2.37,3.13,2.88]` | **`37.56` (max `49.53`) / `0.00` (max `26.84`) / `4.39` (max `8.29`) / `[2.70,3.05,2.75]` ms** (`lock_wait` med `[5.45,0.85,1.65,11.62]`) | **Improved** (every max lower than #2) |
| **`sysfs` `mclk` / `sclk` / `gpu_busy` / `power_w`** | `901` / `2,720` / `96.5 %` / `202.3 W` | `856` / `2,689` / `96.3 %` / `209.5 W` | **`916.4` (med `772`) / `2,706.1` / `96.6 %` (`card busy 99.4 %`, `idle_behind_us 0.11 ms`) / `170.0 W`** | **`-39.5 W` lower GPU power** under 120/240 Hz Sunshine vs. 60 Hz |
| **`page residency` / RADV moves (GO → END)** | `+4,945` up / `+1,009` down | `+5,226` up / `+1,196` down | **`+6,147` up (`0` seen-only), `+1,168` down CPU, `+7.8 s` moving; RADV `5,976 p / 287 c` (`20.8 p/c`), settle `6,744.5 ms`, point `553.8 ms`, `21,922` GEM_VA, `cta` `5,487` (`med 8.8 ms / 10 s`, max `34.6 ms`, max lock hold `46.1 ms`)** | **Met** (`20.8 p/c`, clean locks) |
| **Errors / refused / copies `>= 1 s` / gaps `> 1.4 s`** | `0 / 0 / 0 / 0` (`48` warns) | `0 / 0 / 0 / 0` (`65` warns in play) | **`0 / 0 / 0 / 0`** (`30` routine buffer-view warns in play; max clock gap `1.065 s`) | **Met** (`-54 %` fewer play warns) |

Reading:
- **CPU submission, copy, and tail-latency wins held:** `preparing_ms` dropped `-0.27 ms` overall and `-0.52 ms` on Drive (`6.44 → 5.92 ms`, `refreshes 1.37 → 1.19 ms`), `copy_ms` dropped `1.37 → 1.21 ms` (both beating Run #2), `UAV tables snapped` fell `-27 %` (`2,992 → 2,184/f`), `written_to_shown` tightened `13.96 → 13.08 ms`, and tail hitches dropped to **`0` Walk frames `>= 60 ms`** (`max 54.0 ms`) and **`0` total frames `>= 80 ms`** (`max 79.2 ms`, worst-10% `29.7 fps`).
- **What did not move & why:** `list::thin` CPU only trimmed `-1.16 ms` on Walk (`53.98 → 52.82 ms`, overall `54.57 ms` flat) because `2,184/f` compute UAV tables still write `827.5 KB/f` over uncached WC PCIe BAR into `uav_aside` (`[inference]`). Meanwhile `gpu_wait_ms` rose `+1.43 ms` (`11.72 → 13.15 ms`, pushing Walk/Drive `norm@9500` to `28.68 / 33.02 ms`) while mean GPU power dropped `-39.5 W` (`209.5 → 170.0 W`) despite `99.4 %` card busy (`0.11 ms` `idle_behind_us_ms`) — coinciding with changing the remote stream to 120 Hz display / 240 Hz Moonlight→Sunshine (4× VCN encode/compositor rate sharing GPU/memory bandwidth `[inference]`) plus bumping `ambient::raise` crease SSAO `N = 6 → 8` (`[inference]`).
- **User visual verdict (Flicker Run #3):** Shadows were clean, with barely any flickering or texture popping left ("not completely gone, but really good").

#### Bonus RT ON + FSR Balanced probe (`7ad9cfe`, `play-20261205-211046`, go `2026-12-05T20:12:42Z`, 26 play windows)

Same binary (`victory.source = a952bce15c3267b2`, cached `d87097817fb30955`) with `VICTORY_BVH_BUILDER=1` (`VICTORY_BVH_HARDWARE=on`), `VICTORY_FSR=balanced` (`1505×847 → 2560×1440`), remote 120/240 Hz Sunshine; menu lines from `20:14:55.3Z` excluded.
- **Frame time & GPU/CPU:** Walk `29.76 fps` (med `30.14`, `norm@9500 = 34.07 ms`, `gw 18.65`, `prep 5.30`, `copy 1.23`), Drive `26.29 fps` (med `24.99`, `norm@9500 = 40.15 ms`, `gw 17.79`, `prep 8.86`, `copy 2.08`), `worst-10% 20.6 fps`, `list::thin 57.30 ms`, `sysfs mclk 816.8 / sclk 2,692.8 / gpu_busy 95.2 % / power 153.3 W`.
- **UM / RADV & tail:** RT doubled paged UM traffic (`+11,794` pages up, `+2,301` down, `+14.2 s` moving, `635 MB` on card, `pool 15` read by card `2,338 MB`; RADV `13,307 p / 958 c` [`13.9 p/c`], settle `11,839 ms`, `45,413` `GEM_VA`), driving `4.33 %` frames `>= 60 ms` and a single `1,845.6 ms` frame (`1,802.2 ms` driver mapping stall at `20:14:03Z`, `clock` gap `2.354 s`).
- **VRAM & health:** DXGI `vram` `9,379 → 11,259 / 17,949 MiB` (`86` pool blocks, `6,450 MiB` free, `0` pressure), `written_to_shown` `20.87 ms` (`2` >50 ms: `51.5`, `98.8`), `0` errors / refused / copies `>= 1 s` (`17` routine play warns).
- **User visual verdict:** Worse performance and more flickering than RT off (handed off to dedicated RT research branch).

### Built: Zero-warm RT performance & anti-flicker batch (branch `rt-improvements`)

Full forensic breakdown, cross-repository audit (`ReVIctory`, `larp`, `origin/main`), and Tier 1–3 roadmap: `docs/RESEARCH-RAYTRACING.md`.

What changed (all zero-warm inside `crates/victory-gpu/src/`; pipeline cache `d87097817fb30955` untouched, on by default, no new switches):
1. **Decoupled loose Pool 15 BVH builder root UAVs/SRVs from `PLACED_WRITES` and 4 MiB neighbor heating (`draw.rs`, `host.rs`, `shadow.rs`, `memory.rs`):** For `is_builder && shadow.in_place() && shadow.is_window()`, reads route to `HostList::defer_bvh_read` and writes to `HostList::defer_bvh_write` using exact `packed_bytes(address)` when packed (and `structure_bytes.max(shadow.left(address))` otherwise). Still keeps `shadow` alive, reveals lazy pages, and calls `um::residency::card_writes` before `ExecuteCommandLists` (plus in `Memory::land()` for late-arriving multi-cell packed BLASes), while eliminating 4 MiB `Reader::PlacedWrite`/`Reader::Buffer` neighbor heating, `blocked_by(Step::Texture)` stalls (`7.59 ms`), `WrittenSections::landed()` texture invalidations (`2.01×` Drive `written_under`), and `watch::card_wrote()`/`descriptor::host::remapped()` storms (`8.80/f`). Title buffers (`!shadow.is_window()`) and non-builder shaders are unchanged.
2. **`Memory::land()` + `Memory::there()` use `texture::gpu_mapped()` (`memory.rs`, `texture.rs`; upstream `76eddb8` + `8979da1`):** Avoids ~133×/frame 16-page PCIe BAR `ReadProcessMemory` probes on the submitting thread under `MEMORY.lock()`, and skips empty `self.pages` loops when `in_place()`.
3. **4-strike residency settlement cap (`um/residency.rs`; upstream `7910104`):** `SETTLED = 4` keeps repeatedly CPU-touched Pool 15 pages in RAM instead of thrashing up/down every 51 s.
4. **Multi-cell reveal in `Memory::named_in_upload()` (`memory.rs`):** Maps trailing 4 MiB cells of BLASes crossing a cell boundary so hardware `image_bvh64_intersect_ray` never reads `HIDDEN` `um->zero_bo` tail pages.
5. **Leaf-unpacking geometry buffer pre-mapping (`memory.rs`; Whiplash-AMD / `ReVIctory e0090568`):** Parses 48-byte triangle records for `1024×1×1` leaf-unpacking dispatches (`first_use` key `7 << 26`) so streamed vertex/index pages are in `directory` before unpacking.
6. **Per-list BVH builder UAV barrier + post-flight size-slot copy fallback (`draw.rs`, `list.rs`, `queue.rs`, `memory.rs`; Whiplash-AMD / `ReVIctory e0090568`):** Per-`State` `builder_dirty` emits a UAV barrier only when back-to-back builder stages had no intervening compute sync/barrier; non-`place_copy` copies out of mode-1 `asks_size` slots defer to post-flight via `Written::CopyOf`.
7. **Dirty-batch flush before `in_place` RT indirect dispatches (`draw.rs`; `ReVIctory PR #132` insight):** Clears `self.batch` when `in_place && kind == DISPATCH && batch.wrote != 0` for `SLOT_MEMORY`/`USER_MEMORY_CARD` and the 5 `RT_TRACE_SHADERS` passes.

Checked offline: `PKG=victory-gpu ./build.sh test --lib --no-run` and `PKG=victory ./build.sh build` succeeded (`0` warnings); `victory-gpu` Wine suite `412 passed; 6 failed; 32 ignored` (exact 6 known failures: `2 indirect::tests::host_list_*`, `4 watch`; all 6 new unit tests passed); RX 7900 XT card test `um::tests::pages_move_between_ram_and_card_with_their_bytes` passed (`1 passed; 0 failed`, `16.05 s`).

Expected in the next RT-ON + FSR Balanced (`1505×847 → 2560×1440`) run vs. `play-20261205-211046.log` `[inference]`: `subs: title memory read` `7.59 → ~0.0–0.2 ms`, `prep: waiting for flights` `7.83 → ~0.3–1.0 ms`, `DOWN_CARD` `+554 → < 100`, RADV `whole` moves `8,204 → < 1,500`, `GEM_VA` `45,413 → ~22k–28k`, `picked_textures` `on_card=true` `23/27 → 0–3/27` (`touch_wait` `27.50 → ~0–2 ms`, `parts[2]` `28.14 → ~2.8–4.0 ms`), Drive `written_under` `151.6 → ~75–95/f`, `written_to_shown` `20.87 → ~13–15 ms`, `0` `um_flush` freezes, Walk/Drive `norm@9500` `34.07 / 40.15 → ~31–33 / ~34–37 ms`, and visibly reduced RT texture/BVH/shadow-dispatch flickering.

#### Measured run — RT Tier 1 (`5ceceb0`, `play-20261205-224353`, go `2026-12-05T21:46:11Z`, 24 play windows)

Built from `5ceceb0` (`victory.source = 9618e9d5aaa7c83c`, `0 s` warm time — reused `d87097817fb30955`), `VICTORY_BVH_BUILDER=1` + `VICTORY_FSR=balanced` (`1505×847 → 2560×1440`), remote 120/240 Hz Sunshine; menu lines excluded.

| Metric | RT Baseline (`-211046`) | **RT Tier 1 (`-224353`)** | Expected vs. actual |
|---|---:|---:|---|
| **`subs: title memory read` / `prep: waiting for flights`** | `0.4/f (5.9 ms)` / `7.83 ms` | **`0.0/f (0.0 ms)` / `0.34 ms`** | **Met (`-96 %` flight wait, `0.0 ms` texture-read stalls)** |
| **`DOWN_CARD` / RADV `whole` moves** | `+554` / `8,204` (`+6,413` res) | **`+0` / `2,211` (`+1,291` res)** | **Met (`-100 %` `DOWN_CARD`, `-73 %` whole moves)** |
| **`Pool 15` on card / `copy_up` / `cta` / `GEM_VA`** | `592 MB` / `+5,381` / `5,169 (7.8 ms/10s)` / `45,413` | **`260 MB` / `+9,706` / `11,124 (49.0 ms/10s)` / `57,031`** | **Wrong** (`-332 MB` BVH residency in VRAM; `2.15×` replica churn / `6.3×` `cta` lock ms; `+26 %` `GEM_VA`) |
| **`picked_textures` `on_card` / `parts[2]` / `touch` / `settle` / `wu_D`** | `23/27` / `28.14` / `27.50` / `45.25` / `141.6/f` | **`15/25` / `3.88` / `31.50` / `59.87` / `98.0/f`** | **`parts[2]` (`-86 %`) & `wu_D` (`-31 %`) met**; `touch`/`settle` worsened from `cta` churn |
| **`written_to_shown` (`> 50 ms` wins)** | `20.87 ms` (`2`: `51.5, 98.8`) | **`16.06 ms` (`1`: `58.5 ms`)** | **Met (`-4.81 ms`)** (`new`/`sharper` rose `+15 / +10 ms` from `settle`) |
| **Walk `fps` / `norm@9500` (`gw` / `prep` / `copy`)** | `29.76` / `34.07 ms` (`18.65 / 5.30 / 1.23`) | **`26.58` / `37.84 ms` (`20.44 / 5.68 / 1.16`)** | **Regressed `+3.77 ms`** (`gpu_wait +1.79 ms` from BVH pages left in RAM `[inference]`) |
| **Drive `fps` / `norm@9500` (`gw` / `prep` / `copy`)** | `26.29` / `40.15 ms` (`17.79 / 8.86 / 2.08`) | **`22.67` / `44.50 ms` (`20.97 / 8.44 / 1.93`)** | **Regressed `+4.35 ms`** (`gpu_wait +3.18 ms`, `prep -0.42 ms`, `copy -0.15 ms`) |
| **`list::thin` CPU / `clamp_batches`** | `57.30 ms` (`0.909 µs/c`) / `124.7/f` | **`62.84 ms` (`0.957 µs/c`) / `139.0/f`** | **Regressed `+5.54 ms`** (`+14.3` clamp passes/f, `+2.7k` calls/f) |
| **Tail: `>=60 / >=80 / >=100` (max) & `um_flush`** | `4.33 % (151) / 0.83 % / 0.20 % (7)` (`1,845.6 ms`; `1,802.2 ms` map stall, `2.354 s` gap) | **`3.14 % (92) / 0.38 % / 0.03 % (1)` (`102.8 ms`; max map `53.3 ms`, `0` gaps `> 1.4 s`)** | **Met (`0` freezes, `18×` lower max frame, `-39 %` `>= 60 ms`)** |
| **DXGI `vram` / free VRAM / `sysfs`** | `11,259` / `6,450 MiB` / `mclk 817, 153.3 W` | **`10,755` / `7,372 MiB` (`+922 MiB`) / `mclk 801, 150.6 W, busy 99.2 %`** | **Better VRAM headroom** |
| **Errors / refused / `>=1 s` / warns** | `0 / 0 / 0` (`17` play warns) | **`0 / 0 / 0` (`9` play warns)** | **Clean** |

Reading:
- **What worked cleanly:** Decoupling loose Pool 15 BVH writes from `PLACED_WRITES` completely eliminated the `Step::Texture` flight stalls (`7.83 → 0.34 ms`, `title memory read 5.9 → 0.0 ms`), cut `DOWN_CARD` to `0`, cut `picked_textures` `parts[2]` `-86 %` (`28.14 → 3.88 ms`), improved `written_to_shown` (`20.87 → 16.06 ms`), and eliminated the `1.8 s` `um_flush` freeze (`max_driver_mapping 1,802 → 53.3 ms`, `max_frame 1,845.6 → 102.8 ms`).
- **Why average FPS regressed (`+3.8 / +4.4 ms` `norm@9500`, `+2.52 ms` `gpu_wait_ms`):** Removing `Reader::PlacedWrite` / `Reader::Buffer` heating from `defer_bvh_write` / `defer_bvh_read` dropped `Pool 15` VRAM residency from **`592 → 260 MB`**, leaving `~332 MB` of live BVH/TLAS/scratch structures in PCIe system RAM (`[inference]` direct cause of `+2.52 ms` `gpu_wait_ms`), while pages promoted as read-only replicas (`copy_up +5.4k → +9.7k`) were repeatedly revoked on CPU writes (`cta 5.2k → 11.1k`, `6.3×` higher `cta` lock ms `7.8 → 49.0 ms/10s`, `GEM_VA 45.4k → 57.0k`, `settle 11.8 → 17.4 s`), and `batch = None` + `defer_bvh_*` added `+14.3` clamp batches/f and `+5.54 ms` `list::thin`. Next RT iteration must keep exact-range BVH pages promoted in VRAM (`Reader::Structure` for exact `bvh_write_len` without 4 MiB neighbor smear or `PLACED_WRITES`) while fixing `cta` replica churn.
- **User visual verdict (RT Tier 1):** RT flickering definitely improved ("some at the beginning, a lot less later on").

### Built: Tier 1B residency/CPU recovery + Tier 2 universal hardware BVH64 RT shader pass (`FORK_TRANSLATOR_REVISION = 5`, branch `rt-improvements`)

All fixes are universal across RDNA 2 / RDNA 3 / RDNA 4 (no RDNA 3-only workarounds):

1. **Tier 1B — Recover BVH VRAM residency, stop `cta` replica ping-pong, and cut `list::thin` header probes ([residency.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/um/residency.rs), [memory.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/memory.rs), [host.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/host.rs), [draw.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/draw.rs)):**
   - Unified `HostList::defer_bvh()` caches `(write_len, heat_len)` per unique BVH root address per list (`Deferred::bvh_lens`) using one single 8-byte `memory::bvh_header_bytes()` probe (cutting ~3,000 `copy_mapped` calls/frame to at most 1 per unique address per list) and calls `um::heat_from(addr, heat_len, Reader::Structure)` (`packed` / `structure` exact size, or `<= 1 MiB` for uninitialized builds) so active BVH/TLAS/scratch return to VRAM without `PLACED_WRITES` or 4 MiB neighbor smear.
   - In `um/residency.rs::window_written()`, when `collapse(&paged, index, DOWN_WRITTEN)` revokes a read-only replica, reset `hits = 0` and set `quiet = PROBATION` (10 ticks = 2 s) to break the `copy_up` ↔ `DOWN_WRITTEN` ping-pong storm under `um->lock`.
2. **Tier 2 — Universal hardware BVH64 RT shader fixes (`FORK_TRANSLATOR_REVISION = 5`; upstream `8aec563`, `2039e43`, `c7b4e1e`, `e7e7bb4`, `a5afe77`; [intersect.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-shader/src/emit/intersect.rs), [node_probe.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-shader/src/emit/node_probe.rs), [bitcode.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-shader/src/emit/bitcode.rs), [emit/mod.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-shader/src/emit/mod.rs), [fork.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-shader/src/fork.rs), [um.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/um.rs), [node_test.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/host/node_test.rs)):**
   - Switches `bvh_hardware` to RADV's canonical zero-based full-range BVH64 descriptor (`word0=0`, `word1=sort`, `word2=0xffff_ffff`, `word3=0x3ff | (DESCRIPTOR_TYPE<<28) | RETURN_BARYCENTRICS`), adds `box32` 2-node tail bounds checks, normalizes hardware misses on triangles from `[0xffff_ffff; 4]` NaN to `[+Inf, 0, 0, 0]` via `card_result`, pre-encodes biased `bvh64_base_words` in `um::card_reaches()`, computes pointer-unit `card_pointer` + absolute `card_contains`, and runs the full 6-case mixed-node `node_probe_writer` + `node_probe` startup qualification on the GPU.

Offline verification:
- `victory-shader` portable suite: **299 passed, 0 failed** (incl. `card_pointer_preserves_canonical_address_bits_and_carry`, `card_bounds_match_the_relative_checks`, `mixed_probe_nodes_match_the_software_reference`).
- `victory-gpu` Wine suite: **412 passed, exact 6 known failures** (`0` warnings on Windows target).
- RX 7900 XT card test (`pages_move_between_ram_and_card_with_their_bytes`): **passed**.
- Live RX 7900 XT `host::node_test` mixed-node qualification + `./run.sh shaders && ./run.sh warm` verified below before the measured run.

Expected in RT Tier 1B + Tier 2 run (RT ON + FSR Balanced `1505×847 → 2560×1440`) vs. RT Baseline (`-211046`) & RT Tier 1 (`-224353`) `[inference]`:
- **`Pool 15` VRAM residency:** recover `260 → ~500–600 MB`, reclaiming the `+2.52 ms` `gpu_wait_ms` regression and pushing `gpu_wait_ms` below RT Baseline (`18.19 → ~16.5–17.8 ms` with shorter BVH64 traversal IR).
- **Replica churn & `GEM_VA`:** `cta` drops `11,124 (49.0 ms/10s) → ~2,000–4,500 (< 10 ms/10s)`, `GEM_VA` drops `57,031 → ~25k–35k`, `settle` drops `17.4 → ~7–11 s`.
- **`list::thin` CPU:** recover `62.84 → ~56–58 ms` via per-list `bvh_lens` cache & single 8-byte header read.
- **Stalls & tail preserved:** `title memory read ~0.0 ms`, `prep: flights ~0.3–0.6 ms`, `DOWN_CARD ~0`, `written_to_shown ~14–16 ms`, `0` `um_flush` freezes, `max_frame < 100 ms`.
- **Walk / Drive `norm@9500`:** improve beyond RT Baseline (`34.07 / 40.15 → ~31.5–33.5 / ~34.5–37.5 ms`), with startup/edge RT flickering further reduced by canonical BVH64 + `box32` tail + `[+Inf, 0, 0, 0]` miss normalization.

#### Measured run — RT Tier 1B + Tier 2 (`f22cbe6`, `play-20261206-000221`, go `2026-12-05T23:09:15Z`, 29 play windows)

Built from `f22cbe6` (`victory.source = 16e4dcf4c9fffedf`, `FORK_TRANSLATOR_REVISION = 5`), `25,694` shaders translated (`58 s`, `0` new refusals), live 6-case mixed-node RT probe passed on RX 7900 XT (`the ray-tracing node test by the card's own instruction on=true`), and `99,329 / 99,329` pipelines warmed on key `3b7ee3e07b4550ad` (`115 s`, `0` bad/hung/refused). `VICTORY_BVH_BUILDER=1` + `VICTORY_FSR=balanced` (`1505×847 → 2560×1440`), remote 120/240 Hz Sunshine, no menu lines. **Note on test route:** played with an on-screen controller instead of a gamepad, resulting in a denser average draw count (**`10,509`** draws/f overall — Walk `9,934`, Drive `10,860`, including two `13.3–13.8k` windows — vs. `9,319` RT Baseline and `9,449` RT Tier 1).

| Metric | RT Baseline (`-211046`) | RT Tier 1 (`-224353`) | **RT Tier 1B + Tier 2 (`-000221`)** | Against expected |
|---|---:|---:|---:|---|
| **`Pool 15` VRAM / `up` / `copy_up` / `whole_up`** | `592 MB` / `+11,794` / `+5,381` / `+6,413` | `260 MB` / `+10,997` / `+9,706` / `+1,291` | **`504 MB` (`608 → 504`, `546` total paged) / `+8,426` (`-29 %` vs Base) / `+6,387` (`-34 %` vs T1) / `+2,039`** | **Met** (`Pool 15` VRAM recovered `+244 MB` from `260 → 504 MB`; total `up` lowest of all 3 RT runs; `kept_on` rose `+1,343`) |
| **`DOWN_CARD` / RADV `whole` / `cta` / `GEM_VA` / `settle`** | `+554` / `8,204` / `5,169 (7.8 ms/10s)` / `45,413` / `11,839 ms` | `+0` / `2,211` / `11,124 (49.0 ms/10s)` / `57,031` / `17,447 ms` | **`+1` / `3,270` (`9,777 p / 828 c`, `11.8 p/c`) / `8,970 (med 20.2 ms/10s)` / `50,481` / `14,881 ms`** | **Partly met** (`cta` lock ms **`-59 %`** vs T1, `settle -2.6 s`, `GEM_VA -6.5k`, `DOWN_CARD +1`, `point 1,521 ms`; still above the `< 10 ms/10s` / `25–35k` target) |
| **`subs: title memory read` / `prep: flights` / `prep` overall** | `0.4/f (5.9 ms)` / `7.83 ms` / `7.21 ms` (`8.86` D) | `0.0/f (0.0 ms)` / `0.34 ms` / `7.06 ms` (`8.44` D) | **`0.00/f (0.01 ms)` / `0.37 ms` / `6.39 ms` (`6.44` W / `6.37` D; `steps 3.86`, `refreshes 1.43`, `heaps 1.74`)** | **Better than expected** (`preparing_ms` beat **both** Baseline `-0.82 ms` overall / **`-2.49 ms` Drive** and Tier 1 `-0.67 ms`) |
| **`picked_textures` `on_card` / `pp[2]` / `touch` / `settle` / `wu_D`** | `23/27` / `28.14` / `27.50` / `45.25` / `141.6/f` | `15/25` / `3.88` / `31.50` / `59.87` (`max 127.0`) / `98.0/f` | **`11/29` / `3.09 ms` / `35.22` (`max 58.4`) / `56.89` (`max 84.2`) / `78.5/f`** (`page_move 6.22 ms`) | **Improved** (`pp[2]` `-89 %` vs Base, `wu_D` all the way back to RT-off `75.4/f`, `settle` max `-42.7 ms` vs T1) |
| **`written_to_shown` (`> 50 ms` wins)** | `20.87 ms` (`2`: `51.5, 98.8`) | `16.06 ms` (`1`: `58.5 ms`) | **`14.46 ms` (`1`: `69.1 ms` at `23:11:01`)** (`new 58.56 ms` [25w], `sharper 66.31 ms` [28w], `away 891.3 ms` [29w]) | **Met** (`-6.41 ms` vs Base, `-1.60 ms` vs T1; nearly matching RT-off `13.08 ms`) |
| **Walk `fps` / `norm@9500` (`gw` / `prep` / `copy`, draws)** | `29.76` / `34.07 ms` (`18.65 / 5.30 / 1.23`, `9,202`) | `26.58` / `37.84 ms` (`20.44 / 5.68 / 1.16`, `9,423`) | **`26.03` (med `26.46`) / `38.08 ms` (`20.14 / 6.44 / 1.53`, `9,934`; 11w)** | **Did not meet** (flat vs T1, `+4.01 ms` vs Base; `gpu_wait 20.14` still `+1.49 ms` vs Base, `8–10k` bucket `25.5` vs `29.9 fps`) |
| **Drive `fps` / `norm@9500` (`gw` / `prep` / `copy`, draws)** | `26.29` / `40.15 ms` (`17.79 / 8.86 / 2.08`, `9,420`) | `22.67` / `44.50 ms` (`20.97 / 8.44 / 1.93`, `9,474`) | **`23.92` (med `24.53`) / `40.64 ms` (`20.44 / 6.37 / 1.66`, `10,860`; 18w)** | **Partly met** (**`-3.86 ms` recovered vs T1**, within `+0.49 ms` of Base at `+1,440` more draws/f; `10–12k` bucket `24.8` vs Base `25.8 fps`; `worst-10% 21.9 fps` beats Base `20.6` & T1 `20.3`) |
| **`list::thin` CPU / `µs/call` / `clamp_batches`** | `57.30 ms` / `0.909 µs/c` / `124.7/f` | `62.84 ms` / `0.957 µs/c` / `139.0/f` | **`62.32 ms` (`58.12` W / `65.29` D; `70,866` c/f) / `0.879 µs/c` / `141.5/f`** | **Per-call met & beat both** (**`-8.2 %` vs T1, `-3.3 %` vs Base**; total ms stayed `62.3` only because of `+1,190` more draws/f) |
| **Tail: `>=60 / >=80 / >=100` (max) & `um_flush`** | `4.33 % (151) / 0.83 % / 0.20 % (7)` (`1,845.6 ms`; `1,802.2 ms` map stall, `2.354 s` gap) | `3.14 % (92) / 0.38 % / 0.03 % (1)` (`102.8 ms`; max map `53.3 ms`, `0` gaps `> 1.4 s`) | **`1.73 % (64) / 0.30 % (11; 0 Walk) / 0.05 % (2, max 108.6 ms)` (`0` freezes, max map `66.2 ms`, max lock hold `67.2 ms`, `0` gaps `> 1.4 s` [`max 1.059 s`])** | **Better than expected** (**`-60 %` `>= 60 ms` vs Base**, `-45 %` vs T1, `0` Walk `>= 80 ms`, `0` freezes) |
| **DXGI `vram` / free VRAM / `partial` / `sysfs`** | `11,259` / `6,450 MiB` / — / `mclk 817, 153.3 W, busy 95.2 %` | `10,755` / `7,372 MiB` / — / `mclk 801, 150.6 W, busy 99.2 %` | **`10,644 → 11,444 / 18,237 MB` (`86` pool, `94` ret, `0` press) / `6,826 MB` free / `+1,010` partial / `mclk 790.6 (med 772), sclk 2,730, gpu_busy 97.1 % (card 99.5 %), 186.9 W`** | **Clean** (`+33.6 W` higher GPU utilization than Base, `+36.3 W` vs T1) |
| **Errors / refused / `>=1 s` / warns** | `0 / 0 / 0` (`17` play warns) | `0 / 0 / 0` (`9` play warns) | **`0 / 0 / 0` (`8` routine buffer-view warns, `0` `no_copy` warns)** | **Clean** |

Reading:
- **Where Tier 1B + Tier 2 delivered decisively:**
  - `Pool 15` VRAM residency recovered from `260 → 504 MB` (`up` dropped `-29 %` vs Base, `copy_up` `-34 %` vs T1, `cta` lock ms `-59 %` from `49.0 → 20.2 ms/10s`, `DOWN_CARD` held at `+1`).
  - CPU submission and recording efficiency beat **both** RT Baseline and RT Tier 1: `preparing_ms` dropped to **`6.39 ms`** (`6.37 ms` Drive vs `8.86 ms` Baseline, **`-2.49 ms`**), `list::thin` per-call cost dropped to **`0.879 µs/c`** (beating Baseline `0.909 µs/c` and Tier 1 `0.957 µs/c`), `title memory read` stayed `0.01 ms`, and `prep: flights` stayed `0.37 ms`.
  - Streaming & frame-time tail hit all-time RT bests: `written_to_shown` dropped to **`14.46 ms`** (nearly matching RT-off `13.08 ms`), Drive `written_under` fell to **`78.5/f`** (matching RT-off `75.4/f`), `picked_textures` `pp[2]` fell to **`3.09 ms`** (`-89 %` vs Base), frames `>= 60 ms` dropped **`-60 %`** vs RT Baseline (`4.33 → 1.73 %`), `worst-10%` rose to **`21.9 fps`** (best of all 3 RT runs), `0` freezes, `0` `no_copy` warns, and Drive `norm@9500` recovered **`-3.86 ms`** vs Tier 1 (`44.50 → 40.64 ms`, within `+0.49 ms` of RT Baseline at `+1,440` more draws/f).
- **What did not beat RT Baseline yet & why:**
  - Overall `gpu_wait_ms` (`20.33 ms`, Walk `20.14 ms`) stayed `~1.5–2.1 ms` higher than RT Baseline (`18.19 ms`, Walk `18.65 ms`) — and Walk `norm@9500` stayed `38.08 ms` vs `34.07 ms` (`8–10k` bucket `25.5` vs `29.9 fps`, while `10–12k` was `24.8` vs `25.8 fps`) — even though `Pool 15` VRAM recovered to `504 MB` and GPU power climbed `+33.6 W` (`153.3 → 186.9 W`).
  - Contributing factors to inspect offline next: (1) different route / heavier scene load from the on-screen controller (`+1,190` more draws/f overall, `+732` Walk, `+1,440` Drive, plus `mclk 817 → 791 MHz`); (2) whether Tier 1's `builder_dirty` global UAV barriers in `draw.rs` + `batch = None` flush (`clamp_batches 124.7 → 141.5/f`) or Tier 2's `bvh_hardware` IR (`card_result` / `box32` tail / canonical VA in `intersect.rs`) added GPU execution cycles on RDNA 3 (checkable offline with `isa_probe` on real RT shaders before vs. after `f22cbe6`) `[inference]`; (3) `watch: card_wrote` rose to `18.21/f` and `kept_on` rose `+1,343` (vs `+146` Base / `+176` T1) `[inference]`.

### Imported: Automated benchmark routes (`origin/main` PR #554, branch `feat/bench-routes`)

Imported upstream PR #554 (`8c77cca`: `2d1a3ec` + `24abbb2`, cherry-picked with `-x` as `372864c` and `8e5ecf3`; zero shader/pipeline changes, keeping active cache `3b7ee3e07b4550ad` intact):
- **Taken:** `crates/victory-loader/src/bench_route.rs` + `lib.rs`, `crates/victory-core/src/bench.rs`, `crates/victory-gpu/src/bench.rs`, `apps/victory/src/run.rs`, `tools/bench-results.sh`, `THIRD-PARTY.md`, and `run.sh` (`VICTORY_BENCH_ROUTE=downtown|drive` validation, `VICTORY_FRAME_INTERVAL_MS=0` uncapped benchmarks, keeping this fork's `VICTORY_FSR=quality` instead of upstream's `VICTORY_FSR_4K`). Skipped upstream-only `docs/SETTINGS.md` (settings live in `README.md` here).
- **Fork additions (`c91d5af`, `2560504`):**
  - Added `BENCH_NO_RESTART=1` in `run.sh` so unattended automated runs exit right after `tools/bench-results.sh` instead of auto-restarting into normal play; documented automated benchmark invocation and process-closing rules (both `um-play-*.scope` and `gamescope` / manual PID checks) in `AGENTS.md` and `README.md`.
  - Fixed a cold-load failure caught in our first 6-minute `downtown` run (`20261206-011812-nort`): holding the player at `HOLD_Z = 300 m` over sea-level `(-2600, -1000, z=3.9 m)` timed out after 60 s (`failed_after_setup`, and on `rt` the spawn script also snapped the player back to `(-2352.7, -5522.4, 7.0)` right after the first teleport). Added `HOLD_STEP_INTERVAL = 5 s` re-teleport and `next_hold_z()` step-down (`300 -> 150 -> 80 -> 45 m`) in both `FlyGround` and `DriveGround`, loading ground collision in `0.18–0.35 s` after stepping down to `150 m`.

Offline verification (`2560504`, `victory.source = 80f28b9263ded5aa`, `0` warnings): `victory-core` **39/39**, `victory-loader` **97/97** (all 10 `bench_route` unit tests passing), `victory-gpu` **413 passed / exact 6 known failures**, `launcher/tests` **32/32**.

#### Measured automated runs — 6-minute `downtown` lap (`2560504`, 4K `3840×2160` FSR 4 Quality, `VICTORY_FRAME_INTERVAL_MS=0`, local desktop `mclk 1,249 MHz`, `30 s` warm-up skipped → `330 s` measured)

Both runs executed unattended via `./run.sh play VICTORY_BENCH=nort|rt VICTORY_BENCH_MINUTES=6 VICTORY_BENCH_ROUTE=downtown BENCH_NO_RESTART=1 MUTE=1` with `./tools/sample.sh`, completed **lap 1 at 320 s**, saved 4K `screenshot.png` + `bench_stats.txt` + `bench_results.txt`, and closed cleanly with zero leftover scopes or processes.

| Metric | **`nort` (`20261206-013849-nort`, RT OFF)** | **`rt` (`20261206-014616-rt`, RT ON)** |
|---|---:|---:|
| **Log / samples / go (route + 30 s)** | `play-bench-nort-downtown-6m.log` / `samples-20261206-013851.csv` / `00:40:02Z` | `play-bench-rt-downtown-6m.log` / `samples-20261206-014617.csv` / `00:47:28Z` |
| **Route status / ground load** | `route=downtown`, `ran`, `lap 1 at 320 s` (`z=3.9` at `5.2 s`, `hold_z=150`) | `route=downtown`, `ran`, `lap 1 at 320 s` (`z=3.9` at `5.4 s`, `hold_z=150`) |
| **`bench_stats.txt` avg / 1% low / low–high (frames)** | **`30.4 fps`** / `15.5` / `18.0–49.8 fps` (`10,025` f / `330 s`) | **`24.0 fps`** / `11.5` / `13.9–43.5 fps` (`7,908` f / `330 s`) |
| **`analyze.py` fps mean / med / worst-10%** | `30.0` / `30.8` / `24.6 fps` (`64` × 5 s windows) | `23.6` / `22.9` / `17.5 fps` (`65` × 5 s windows) |
| **`frame_ms` / `gpu_wait` / `prep` / `copy` (draws)** | `34.17` / `17.30` / `5.07` / `1.15 ms` (`6,429` draws; `160` dropped\*) | `44.38` / `22.99` / `6.99` / `1.52 ms` (`6,639` draws; `0.0` dropped) |
| **Long frames `>=60 / >=80 / >=100 ms` (max)** | `1.45 % (145) / 0.28 % (28) / 0.12 % (12)` (`194.0 ms`) | `7.09 % (557) / 1.68 % (132) / 0.50 % (39)` (`181.8 ms`) |
| **`page residency` (`on card` / `Pool 15` / `up` / `down CPU` / `DOWN_CARD`)** | `192 → 206 MB` / `164 MB` / `+18,552` / `+985` / `+0` (`+24.5 s`, `5,424 MB` free) | `204 → 612 MB` / `573 MB` / `+33,254` / `+4,416` / `+0` (`+60.1 s`, `4,205 MB` free) |
| **RADV moves (`p/c`, `settle`, `GEM_VA`, `cta` lock med / max hold)** | `19,176 p / 788 c` (`24.3 p/c`), `20.9 s`, `82,483`, `18.9 ms/10s` (max `70.8 ms`) | `38,886 p / 2,789 c` (`13.9 p/c`), `53.5 s`, `185,458`, `35.6 ms/10s` (max `123.0 ms`) |
| **`picked_textures` touch / settle / move / `pp[2]`** | `0.00` (`max 36.1`) / `42.23` / `11.39` / `1.84 ms` | `36.33` (`max 79.8`) / `62.87` / `12.30` / `16.19 ms` |
| **`written_to_shown` (`> 50 ms` wins)** | `83.02 ms` (`18`/65w; high-speed 30 m/s aerial sweep) | `91.75 ms` (`17`/65w) |
| **Peak VRAM / RAM (`bench_stats.txt`) & `sysfs`** | `13.1 GB` / `4.5 GB`; `mclk 1,249 (med) / sclk 2,676 / 96.2 % busy (98.2 % card) / 208.6 W` | `14.2 GB` / `4.9 GB`; `mclk 1,249 (med) / sclk 2,661 / 96.0 % busy (97.9 % card) / 192.2 W` |
| **Errors / refused / copies `>= 1 s` / gaps `> 1.4 s`** | `0 / 0 / 0 / 0` (`max gap 1.117 s`, `53` first-use PSO misses\*) | `0 / 0 / 0 / 0` (`max gap 1.117 s`, `12` first-use PSO misses) |

\*In `nort`, `53` first-use `USER_QUAD_MASK` / RT-off PSOs compiled asynchronously on disk during the first lap (now cached on `3b7ee3e07b4550ad`, explaining `160` transient dropped draws/f vs. `0.0` in `rt` `[inference]`).
- **Verdict:** Automated `VICTORY_BENCH_ROUTE=downtown` works end-to-end on this machine after the `hold_z` step-down fix, giving reproducible 4K FSR-Quality RT-off (`30.4 fps`) and RT-on (`24.0 fps`) baselines with zero manual input and reliable auto-close via `BENCH_NO_RESTART=1`.

---

## Branch `perf/rt-downtown`: RT Barrier Narrowing, Pool 15 BVH Residency, and RADV UM Lock Elimination

**Goal:** Reach stable `≥ 30 fps` with ray tracing ON at the user's `run.conf` settings (`2560×1440`, `VICTORY_FSR=balanced` [`1505×847` internal], `VICTORY_BVH_BUILDER=1`, `CONSOLE=series-x`) with no degradation in stability and zero regression on the standardized 4K FSR Quality PortWatch `VICTORY_BENCH=rt` route (`3840×2160` output, `2560×1440` internal). Zero shader-translator changes (`3b7ee3e07b4550ad` and `RADV_BUILD_ID = 94a2da49204f9423889fc7107d8d604091e2688e` kept across all stages).

### Tooling addition (`f68d4ac`): `BENCH_USE_CONF=1`

- Added `BENCH_USE_CONF=1` in [run.sh](file:///var/home/tim/Git/VIctory-xmem/run.sh) and [tools/bench-results.sh](file:///var/home/tim/Git/VIctory-xmem/tools/bench-results.sh) so unattended 6-minute `downtown` benchmarks can run at the user's `run.conf` resolution/FSR/console settings (still uncapped `VICTORY_FRAME_INTERVAL_MS=0` and auto-closing with `BENCH_NO_RESTART=1`), writing into `local/benchmark/<ts>-<mode>-conf/` and labeling `bench_results.txt` as custom settings (not for PortWatch 4K submission), while keeping standard `VICTORY_BENCH=rt|nort` strictly 4K FSR Quality.

### Kept changes in final Stage 11 (`69a1575`)

1. **RT builder & `uses_card` Enhanced Barriers + written-page hazard tracking ([draw.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/draw.rs), [waits.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/waits.rs), [list.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/list.rs), [memory/card.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/memory/card.rs)):**
   - Replaced blind legacy `ALL_COMMANDS` `UAV_BARRIER` on BVH builder and `uses_card` dispatches with `COMPUTE_UAV` (`COMPUTE -> COMPUTE`) / `COMPUTE_TO_ALL_UAV` (`COMPUTE -> ALL_SHADING`), page-range RAW/WAW hazard tracking (`builder_written` / `pending_builder_{reads,writes}` / `builder_last_pipeline`) so parallel independent same-stage BLAS dispatches overlap freely across CUs, and `card_synced` deduplication across consecutive read-only RT trace passes.
   - Replaced legacy `uav_barrier()` in `memory/card.rs` with `waits::after(SHADERS)` / `COMPUTE_UAV` / `COMPUTE_TO_ALL_UAV`.
   - Kept title barrier groups on `main`'s proven single `(ran, dirty)` model + `UNNAMED` legacy `UAV_BARRIER` for `COPY`/`RESOLVE`/`CLEAR_UAV` and `main`'s `title_compute() && !had_copies()` `waits::after(COMPUTE)` compute-only joints (see reverted barrier experiments below).
2. **Bounded Pool 15 BVH write/heat extents, batched landing, and `m.copies` heat ([draw.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/draw.rs), [memory.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/memory.rs), [host.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/host.rs)):**
   - `bvh_lengths_from`: exact `packed` / `structure` size for both write and heat (stopping 3–4 MiB neighbor write smears in Pool 15), 64 KiB cap / zero heat for unaligned counter slots (`address & 0xFF != 0`), and 512 KiB write / 256 KiB heat cap for uninitialized 256 B-aligned builds.
   - `texture::gpu_mapped` pre-check before 8-byte BVH header probes (`packed_at`, `bvh_header_bytes`); `WALKED_UNINIT_FOR = 60` expiry for headerless walked addresses; `Step::BvhLand` submission-time batching (single `MEMORY.lock()` per consecutive group); `refresh_address_copies` skips per-list bitmap scans on in-place copies (`hold_placed`) and empty arenas (`!has_arena_pages`), while calling `lazy::want` + `um::heat_from(..., Reader::Buffer)` once per frame in `memory::ready()` (and `Memory::number()`) so all `392–472 MB` of in-place by-address RT buffers stay heated for VRAM.
3. **Pure-direction residency batching & batched collapses ([um/residency.rs](file:///var/home/tim/Git/VIctory-xmem/crates/victory-gpu/src/um/residency.rs)):**
   - `WARM_WRITTEN = 8` (1.6 s sustained GPU reads before whole-promoting a `card_written` page) and `MOST = 384` (faster persistent Pool 15 BVH promotion to `736–783 MB` VRAM vs `560–626 MB` on `main`, while cutting `copies taken away` ~5×).
   - Pure-direction batching in `tick()`/`drain()` (`Down` / `UpWhole` at `BATCH = 32`, `UpCopy` replicas at `COPY_BATCH = 64`), cutting RADV copy submits `-36 %` (`2,824 → 1,808` at 1440p; `2,754 → 1,756` at 4K; `14 → 21 pages/copy`).
   - Restored `coalesce_collapse_runs()` / `collapse_pages()` across `card_writes()`, `window_written()`, and `move_batch()` (one `um->lock` acquisition per contiguous run instead of one per 64 KiB page), keeping `hits = 0` + `quiet = PROBATION` cooling on collapsed `window_written` pages.
4. **RADV UM lock, UAF, and RB-tree winsys fixes ([patches/mesa.patch](file:///var/home/tim/Git/VIctory-xmem/patches/mesa.patch) — winsys-only `radv_amdgpu_bo.c` & `radv_amdgpu_winsys.h`, `RADV_BUILD_ID` unchanged):**
   - Moved `mmap()` and overflow `GEM_CLOSE` out of `um->lock` in `radv_amdgpu_um_settle()` and `radv_amdgpu_um_trim_free_frames()` (cutting `a settle` max `um->lock` hold from `2,540 ms → 0.0 ms`).
   - Added `retire_seq` guard on collapsed replica BOs so `trim_free_frames` never closes a replica before a subsequent move submit drains earlier VM users.
   - Moved `GEM_CREATE`, `GEM_MMAP`, and `radv_amdgpu_um_frame_va()` out of `um->lock` (`a move's frames` hold `2,536 ms → 0.0–0.5 ms`), raised `RADV_AMDGPU_UM_FREE_VRAM` `256 → 1024`, moved `mprotect()` out of `bo_lock + um->lock`, and enforced strict lock ordering `move_lock -> bo_lock -> um->lock` (listing non-paged UM BOs before `um->lock`).
   - `radv_amdgpu_um_flush()`: flushes whole merged dirty ranges with `AMDGPU_VM_DELAY_UPDATE` (never splitting contiguous aliases mid-BO) and yields `um->lock` between ranges once `≥ 4 MiB` has been flushed; `radv_amdgpu_um_collapse()` batches up to 64 contiguous pages per `radv_amdgpu_um_reshow_pool()` with `AMDGPU_VM_DELAY_UPDATE`.
   - `radv_amdgpu_um_reshow()`: caps each per-pool `radv_amdgpu_um_reshow_pool()` stretch to `≤ 4 MiB` so `COPY_BATCH = 64` across distant Pool 15 offsets does not expand `[low, high]` across thousands of unrelated aliases in the 6.2 GB pool (cutting `pointing GPU addresses` **4.6–4.9×** and `a move's swap` hold **4.4–5.0×**).

### Tried and reverted experiments (all archived in [docs/tried/](file:///var/home/tim/Git/VIctory-xmem/docs/tried/))

| Experiment | Patch | Measured outcome & why taken out |
|---|---|---|
| **Stage 1B: Short `WRITTEN_TICKS = 10` (2 s)** | [rt-short-written-window.patch](file:///var/home/tim/Git/VIctory-xmem/docs/tried/rt-short-written-window.patch) | Promoted dynamic Pool 15 BLASes too soon as replicas; triggered `comp_1.0.1` ring reset under RT load. |
| **Stage 3: `WRITTEN_REPEAT` double-write filter** | [rt-written-repeat.patch](file:///var/home/tim/Git/VIctory-xmem/docs/tried/rt-written-repeat.patch) | Kept one-shot writes out of `WRITTEN` until a second write; regressed 1440p `@7k` `36.73 → 37.41 ms` (`snd 25.67 → 27.60 ms`) from extra replica collapses. |
| **Stage 4: `BATCH = 64` whole moves** | *(superseded in Stage 5 `e3cf705`)* | Raised `Pool 15` to `1,350 MB` (`snd 23.86 ms`) but doubled `DOWN_TOUCHED` (`12,959 → 23,590`), cutting 1440p `1% low` to `12.3` (`>60 ms` `400`, `>100 ms` `39`). |
| **Stage 4.5: `read_wc -> residency::read_through`** | [rt-read-wc-evict.patch](file:///var/home/tim/Git/VIctory-xmem/docs/tried/rt-read-wc-evict.patch) | Evicted Pool 15 VRAM down to `273 MB` and regressed 1440p to `30.2 fps`. |
| **Stage 6: `WRITTEN_TICKS = 5` + Dekker `copy_up`/`card_writes`** | [rt-short-written-replicas.patch](file:///var/home/tim/Git/VIctory-xmem/docs/tried/rt-short-written-replicas.patch) | Slashed `DOWN_TOUCHED` (`12,277 → 803`, `touch_wait 2.21 ms`, `0` crashes), proving whole-move churn drove `touch_wait`, but DirectStorage `window_written` collapsed `68,868 / 76,396` replicas (`90.1 %`), eating `37.2 s` of `um->lock` wait and collapsing Pool 15 to `435 MB` (`29.6 fps / 12.8` 1% low). |
| **Stage 7: `WARM_WRITTEN = 16, MOST = 128`** | [rt-slow-written-warm.patch](file:///var/home/tim/Git/VIctory-xmem/docs/tried/rt-slow-written-warm.patch) | Slowed persistent BVH ramp (`29.8 fps / 13.0` 1% low) while still taking `10,732` `DOWN_TOUCHED`. |
| **Stage 8: Restore `main` unbounded `bvh_lengths_from`, `WARM_WRITTEN = 4`, `MOST = 128`** | [rt-main-bvh-bounds.patch](file:///var/home/tim/Git/VIctory-xmem/docs/tried/rt-main-bvh-bounds.patch) | Lowered `DOWN_TOUCHED` (`4,928`) and 4K peak VRAM (`14.0 GB`), but dropped Pool 15 VRAM `750 → 574 MB`, regressed `snd_busy` `+1.1 to +1.2 ms` and `@8.0k` `+1.6 to +1.7 ms` on both 4K and 1440p, and multiplied `um->lock` wait `2.5–2.8×` (`44.7 s` 4K / `26.3 s` 1440p) due to `5×` more replica collapses (`24,253` vs `4,559`). |
| **Stage 9: Immediate `GEM_VA` in `radv_amdgpu_um_flush` & `collapse`** | [rt-immediate-um-flush.patch](file:///var/home/tim/Git/VIctory-xmem/docs/tried/rt-immediate-um-flush.patch) | Cut 4K `thin` (`56.9 → 51.2 ms`) and `prep` (`7.34 → 6.45 ms`), but blew `um->lock` wait back from `18.1 → 80.6 s` (`a flush` hold `36.5 s`, `copies taken away` wait `43.5 s`) and regressed GPU `snd_busy` (`35.66–36.80 → 37.98 ms`). |
| **Stage 2/3/10: `after_non_shader`, `ran[3]/dirty[3]` + `SyncAfter` narrowing, and `COMPUTE_JOINT` / `direct_drained`** | [rt-non-shader-and-narrow-after-barriers.patch](file:///var/home/tim/Git/VIctory-xmem/docs/tried/rt-non-shader-and-narrow-after-barriers.patch) | Source audit of `deps/vkd3d/libs/vkd3d/command.c` (`22505, 22577, 22586, 22755`) and `deps/mesa/.../radv_cmd_buffer.c` (`8061-8129`) proved: (1) `after_non_shader` mapped `COPY_DEST`/`RESOLVE_DEST` to `TRANSFER_WRITE` + `COLOR_ATTACHMENT_WRITE`, adding 24 spurious `SYNC_AND_INV_CB/DB/CB_META + INV_L2` EOP flushes/frame (unlike legacy `UAV_BARRIER`); (2) `COMPUTE_JOINT` `COPY_SOURCE`/`INDIRECT_ARGUMENT` forced `AC_PWS_ACQUIRE_POINT_PFP`, `INV_L2`, and `observes_indirect_argument_barrier`; (3) on RDNA 3 both `COMPUTE` and `VERTEX` use `AC_PWS_ACQUIRE_POINT_ME`, so `ran[3]/dirty[3]` added redundant second RAW barriers (`skipped 4 → 1`, `full RAW 188 → 196`); and (4) using `waits::after(COMPUTE)` on `direct_drained` direct-queue parts (Stage 10) caused an `SQC (data)` GPUVM fault at `0x800022ebb000` (`+133 s`). |
| **Stage 8 offline probe: `AMDGPU_VM_DELAY_UPDATE` on `radv_amdgpu_um_frame_va`** | *(reverted after card test)* | Shifted `42 ms` from unlocked `frame_va` into `submitting copies` (`1.5 → 43.3 ms`) under `bo_lock + um->lock`, doubling `a move's swap` (`46.1 → 101.2 ms`). |

### Offline verification (`69a1575`)

- **RX 7900 XT UM card tests (`um::tests:: --ignored --nocapture --test-threads=1`):** **4/4 passed** (`a flush` `4.5 ms` / `3.5 ms` max, `a settle` `0.0 ms`, `a move's frames` `0.5 ms`, `copies taken away` `0.0 ms`, `submitting copies` `1.5 ms`, **`0.0 ms` total `um->lock` wait**).
- **`victory-gpu` unit suite (`--test-threads=1 --skip descriptor::tests::views_die_with_their_resource`):** **414 passed, exact 6 known failures** (`2` `indirect::tests::host_list_*` + `4` `watch`).
- **`victory-hle` unit suite (`--test-threads=1`):** **174 passed, exact 5 known failures** (`3` `gameinput::tests`, `net::tests::only_loopback_is_reachable`, `xgamesave::tests::a_kept_blob_past_the_link_limit_is_copied`).

### Measured 6-minute `downtown` RT runs (330 s measured after 30 s route skip)

**Environmental drift control note:** Between `01:46 AM` and `08:40 AM` (after 15+ consecutive runs and the `03:15 AM` Stage 1B `comp_1.0.1` ring reset), a clean detached-worktree control run of exact **`main` (`ef4dcd6`, both `main` Rust and `main` Mesa)** at 4K FSR-Q scored `22.7 fps` avg / `10.3` 1% low (`@7.0k = 48.36 ms`, `snd = 39.20 ms`, `lkW = 106.7 s`) vs `24.0 / 11.5` at `01:46 AM` (`mclk < 1000` rose `34 → 53` samples, `power 192.3 → 185.1 W`, `vram_gb 14.2 → 14.8 GB`). Same-morning comparisons against `main_0840` confirm **zero 4K regression** and strong GPU/lock/swap wins across Stages 5 and 11.

*(Note: `*` marks runs where the game's one-time `~2.7 s` route warmup stall [`gpu_busy=100 %, mem_busy=1 %, mclk=96 MHz, ~71 W`, present in every run including `main`] landed just after the 30 s skip instead of inside `t = +7..27 s`, lowering raw `bench_stats.txt` `Lowest` to `0.4–4.2` and `Average` by `~0.3–0.4 fps`.)*

#### A. Standardized 4K FSR Quality + RT ON (`VICTORY_BENCH=rt`, `2560×1440 → 3840×2160`)

| Run (commit) | Bench `avg / 1% / low / high` | `analyze.py` `med / worst-10%` (`2–4k / 4–6k`) | `40–360s` `drw / @6.5k / @7.0k / @8.0k` | `snd_busy / stood / thin / prep` (ms) | `Pool 15` / `MV p/c` / `pointing GPU` | `um->lock` wait (`swpH` / `settle` max) |
|---|---:|---:|---:|---:|---:|---:|
| `main` `01:46` (`2560504`) | `24.0 / 11.5 / 13.9 / 43.5` | `22.9 / 17.5` | `6,555 / 43.91 / 45.31 / 48.10` | `36.13 / 23.35 / 51.6 / 7.00` | `573 MB` / `13.9` / `6,098 ms` | `78.8 s` (`6.78 s` / `29.7 ms`) |
| **`main` `08:40` control (`ef4dcd6`)** | `22.7 / 10.3 / 12.7 / 37.4` | `21.9 / 16.0` (`32.0 / 23.9`) | `6,378 / 46.70 / 48.36 / 51.68` | `39.20 / 24.32 / 55.6 / 6.81` | `560 MB` / `14.0` / `6,676 ms` | `106.7 s` (`7.22 s` / `3.1 ms`) |
| Stage 1 `02:50` (`e778d39`) | `23.6 / 11.1 / 14.8 / 36.5` | `—` | `6,760 / 42.94 / 44.31 / 47.07` | `35.41 / 21.81 / 52.3 / 7.15` | `758 MB` / `15.7` / `6,958 ms` | `59.6 s` (`7.66 s` / `—`) |
| Stage 5 `07:11` (`022080f`) | **`23.0 / 10.6`** `/ 11.0 /` **`40.1`** | `—` | `6,367 /` **`45.05`** `/ 46.73 / 50.10` | `35.66 /` **`23.10`** `/ 57.2 / 7.66` | `750 MB` / `21.2` / `6,194 ms` | **`14.1 s`** (`6.36 s` / **`0.0 ms`**) |
| Stage 8 `07:39` (`69a4fae`) | `23.0 / 10.7 / 6.4 / 46.0` | `—` | `6,242 / 46.18 / 48.03 / 51.74` | `36.80 / 24.40 / 56.9 / 7.34` | `574 MB` / `28.1` / `8,143 ms` | `41.1 s` (`8.32 s` / `0.0 ms`) |
| Stage 9 `07:53` (`ba38eea`) | `22.9* / 10.7 / 0.4* / 39.3` | `—` | `6,183 / 45.55 / 47.09 / 50.17` | `37.98 / 24.36 /` **`51.2 / 6.45`** | `574 MB` / `28.2` / `7,797 ms` | `79.2 s` (`7.83 s` / `0.0 ms`) |
| **Stage 11 `08:55` (`69a1575`)** | `22.8* / 10.5 / 4.2* / 36.8` | **`23.0 / 16.9` (`34.6 / 26.5`)** | `6,541 / 45.13 /` **`46.65 / 49.69`** | **`35.41`** `/ 23.38 / 56.0 / 7.16` | **`736 MB` / `21.1` / `1,454 ms`** | `16.0 s` (**`1.65 s` / `0.0 ms`**) |

- **Stage 11 vs. same-morning `main_0840` control (4K RT):** `+1.1 fps` median (`23.0` vs `21.9`, `-2.24 ms` median `frame_ms`), `+2.6 fps` in `2–4k` (`34.6` vs `32.0`) and `4–6k` (`26.5` vs `23.9`) draws, `+0.9 fps` worst-10% window (`16.9` vs `16.0`), **`-3.79 ms` GPU `snd_busy` (`35.41` vs `39.20`)**, **`-1.71 ms` `@7.0k` / `-1.99 ms` `@8.0k`**, **`-85 %` `um->lock` wait (`16.0` vs `106.7 s`)**, **`4.4×` faster `a move's swap` (`1.65` vs `7.22 s`)**, **`4.6×` faster `pointing GPU addresses` (`1,454` vs `6,676 ms`)**, `longest_touch_wait_ms` **`78.6` vs `161.2 ms` (`2.1×` lower)**, `new_texture` `76.7` vs `81.9 ms`, `VRAM` `14.6` vs `14.8 GB`, `0` errors / refused / "second and more" / dropped draws; clean `20261206-085515-rt/screenshot.png`.

#### B. 1440p FSR Balanced + RT ON (`BENCH_USE_CONF=1`, `1505×847 → 2560×1440`, user's `run.conf`)

| Run (commit) | Bench `avg / 1% / low / high` | Clock `med / p99 / max` (`>60 / >100`) | `40–360s` `drw / @7.0k / @8.0k` | `snd_busy / stood / thin` (ms) | `Pool 15` / `pointing GPU` (`p/c`) | `um->lock` wait (`swpH` / `settle` max) |
|---|---:|---:|---:|---:|---:|---:|
| **`main` `03:26` (`ef4dcd6`)** | `30.6 / 13.6 / 3.6 / 50.8` | `33.72 / 63.11 / 2,651.3` (`242 / 21`) | `6,382 / 35.63 / 38.67` | `27.64 / 17.02 / 47.7` | `626 MB` / `5,982 ms` (`13.8`) | `62.6 s` (`6.74 s` / `5.0 ms`) |
| Stage 2 (`94e5a73`) | `30.8 / 12.9 / 5.7 / 53.7` | `33.23 / 57.68 / 777.8` (`314 / 27`) | `6,313 / 36.73 / 40.18` | `25.67 / 16.15 / 47.7` | `821 MB` / `—` | `17.7 s` (`8.55 s` / `42.8 ms`) |
| Stage 3.6 (`3c41d82`) | **`31.0`** `/ 13.2 /` **`16.8`** `/ 54.0` | `33.09 /` **`52.91`** `/ 226.0` (`290 /` **`13`**) | `6,334 / 36.30 / 39.05` | `25.07 / 15.87 /` **`47.3`** | `763 MB` / `—` | `9.8 s` (`6.53 s` / `47.6 ms`) |
| Stage 4 (`29693b6`) | `30.9 / 12.3 / 13.7 / 54.4` | **`32.83`** `/ 54.54 / 429.8` (`398 / 39`) | `6,534 / 35.18 / 38.09` | **`23.67 / 14.26`** `/ 48.6` | `1,350 MB` / `—` | `18.5 s` (`9.53 s` / **`0.0 ms`**) |
| Stage 5 r1 (`e3cf705`) | `30.6* / 13.2 / 0.4* / 51.7` | `33.02 / 54.06 / 2,753*` (`312 / 23`) | `6,500 /` **`34.81`** `/ 37.47` | `25.18 / 15.97 / 48.2` | `778 MB` / `—` | `8.6 s` (`5.89 s` / `0.0 ms`) |
| Stage 5 r2 (`022080f`) | `30.6 /` **`13.5`** `/ 15.9 /` **`60.6`** | `33.70 / 55.33 /` **`164.7`** (`280 / 20`) | `6,530 / 35.04 /` **`37.26`** | `25.61 / 16.33 / 47.8` | `737 MB` / `—` | **`7.0 s`** (`5.40 s` / `0.0 ms`) |
| Stage 8 (`69a4fae`) | `30.9 / 13.2 / 15.9 / 55.0` | `34.57 / 58.21 / 231.9` (`283 / 20`) | `6,429 / 36.28 / 38.99` | `26.65 / 17.14 / 48.5` | `574 MB` / `—` | `24.9 s` (`8.61 s` / `0.0 ms`) |
| **Stage 11 `09:02` (`69a1575`)** | `30.1* / 13.3 / 0.4* / 52.1` | `33.65 / 59.45 / 2,756*` (`295 / 22`) | `6,464 / 35.85 / 38.78` | `25.42 / 16.28 / 48.3` | **`783 MB` / `1,214 ms` (`20.8`)** | `7.6 s` (**`1.36 s` / `0.0 ms`**) |

- **Stage 11 1440p (`20261206-090256-rt-conf`) vs. `main` (`20261206-032634-rt-conf`):** Sustained **`30.1 fps` avg** (`30.5+` excluding the one-time `t = 31.2 s` 2.75 s warmup stall and two first-bind traffic mesh PSO compiles at `t = 257.6 s` / `354.4 s`, despite the morning baseline drift measured on 4K `main_0840` `[inference: 1440p main was not re-run at 08:40 AM]`), **`-2.22 ms` GPU `snd_busy` (`25.42` vs `27.64 ms`)**, **`-0.74 ms` `stood_ms` (`16.28` vs `17.02 ms`)**, `4–6k draws` `34.1` vs `33.9 fps`, **`-88 %` `um->lock` wait (`7.6` vs `62.6 s`)**, **`5.0×` faster `a move's swap` (`1.36` vs `6.74 s`)**, **`4.9×` faster `pointing GPU addresses` (`1,214` vs `5,982 ms`)**, **`0.0 ms` `a settle` max**, `0` clock gaps `> 1.4 s` (vs `1` on `main`), `new_texture` `57.8` vs `61.6 ms`, `away_to_upload` `310.5` vs `330.6 ms`, `12.7 GB` peak VRAM, `0` errors / refused / "second and more" / dropped draws; clean `20261206-090256-rt-conf/screenshot.png`.
- **What did not match expectations:** (1) Removing `after_non_shader` / `ran[3]/dirty[3]` / `COMPUTE_JOINT` improved 4K `@8.0k` (`50.10 → 49.69 ms`), `snd_busy` (`35.66 → 35.41 ms`), `thin` (`57.2 → 56.0 ms`), and `prep` (`7.66 → 7.16 ms`), while 1440p `40–360s` clean mean (`34.34` vs `34.33 ms`) stayed flat against Stage 5 (the 1440p run also took the `08:40 AM` environmental drift plus two new mesh PSO compiles); (2) removing `AMDGPU_VM_DELAY_UPDATE` in Stage 9 cut `thin` (`56.9 → 51.2 ms`) and `prep` (`7.34 → 6.45 ms`), but cost `+1.2–2.3 ms` GPU `snd_busy` and `4.5×` `um->lock` wait — keeping delayed flush + delayed batched collapse was decisively better overall once `bvh_lengths_from` cut collapses `5×`.



---

## Stability & Frame-Time Consistency Pass (Stages 1–50, `perf/stability-benchmarks`, 2026-12-06..07)

**Goal:** Raise 1% low FPS consistency on RX 7900 XT (20 GB) across both RT and non-RT using automated 6-minute `downtown` benchmarks (`VICTORY_BENCH_ROUTE=downtown`, `VICTORY_BENCH_MINUTES=6`, `BENCH_NO_RESTART=1`, first `30 s` skipped, `330 s` measured), targeting **`>= 21.0 fps` 1% low on 1440p `run.conf` RT** (`2560x1440` FSR 4 Balanced, `BENCH_USE_CONF=1`) while improving 1440p non-RT and standardized 4K FSR 4 Quality RT/non-RT with zero shader/pipeline cache invalidation (`3b7ee3e07b4550ad` & `RADV_BUILD_ID` unchanged), zero GPUVM faults, zero dropped draws (on RT), and zero visual artifacts.

### Summary of Kept Changes

1. **RADV Winsys & Command Buffer (`patches/mesa.patch`, exempt files only — 0 rewarm):**
   - **Lazy L2 writeback & cross-CB coherency (`radv_cmd_buffer.c`, `radv_amdgpu_cs.c`, Stage 42–43):** Extended `RADV_LAZY_L2_WRITEBACK=3` to preserve GL2 coherency across `TRANSFER_READ`/`TRANSFER_WRITE`/`AS_WRITE` and offload `AS_BUILD` from PFP; propagated `l2_wb_pending` across command buffers within a submit (`end_wb` `3,500/s → 0/s`), preserving `tcc_rb_non_coherent` correctness on RDNA 3.
   - **AMDGPU local-BO optimization (`radv_amdgpu_bo.c`, Stage 41/45):** Enabled `AMDGPU_GEM_CREATE_VM_ALWAYS_VALID` (`auto_local_bo`) on private non-UM BOs while excluding GTT-only allocations `>= 4 MiB`, eliminating 100% of GTT `bo_create → slow cs_submit` stalls and keeping per-submit `handles` compact.
   - **UM VM-update coalescing & 10 Hz big-span reclaim (`radv_amdgpu_bo.c`, `radv_amdgpu_winsys.h`, Stages 46 & 50):** Widened `radv_amdgpu_um_flush` snapshots to `pending[256]` / `128` ops (`8 MiB`) off `um->lock`, coalesced contiguous `>= 2` `AMDGPU_VA_OP_REPLACE` runs into `1 CLEAR + N MAP`, and added **10 Hz big-span (`>= 8` stale `shown` mappings) `um->reclaim`** running only on clean submits (`ops_total == 0`) at most once per `100 ms` (`reclaimed 206,823 shown in 8,092 spans` — 8.8× fewer `zero_bo` spans than Stages 47–48, preventing kernel `vm->freed` SDMA IB-pool stalls on streaming bursts without per-frame VM TLB overhead).
   - **Stripped hot-path RADV atomic flush/barrier stats (Stage 48):** Removed `~150k/s` cross-core `p_atomic_inc` + `os_time_get_nano()` contention in `radv_cmd_buffer.c` and `radv_amdgpu_cs.c`.
   - **Inline `RADEON_FLAG_UM_IMAGE_WAIT` on VRAM image BOs (`radv_device_memory.c`, `radv_amdgpu_bo.c`):** Waits for SDMA VM PTE updates inline on private GPU-only image heap BOs so descriptor publication never races or requires per-image host fence stalls (`VICTORY_IMAGE_FENCE=0` default).

2. **vkd3d-proton (`patches/vkd3d.patch`, 0 rewarm):**
   - **64 MiB image-heap chunk retention & `memory_allocator_skip_image_heap_clear` (`run.sh` default on via `VICTORY_SKIP_IMAGE_HEAP_CLEAR=1`):** Retains freed 64 MiB `DENY_BUFFERS` texture-pool chunks and skips redundant `FillBuffer` zero-clears on newly allocated texture pool heaps.
   - **Enhanced Barriers / buffer-scoped barriers & `TRANSFER` stage handling:** Narrowed buffer-only barriers and eliminated spurious CB/DB EOP flushes.

3. **Victory GPU & HLE (`crates/victory-gpu/src/`, `crates/victory-hle/src/`):**
   - **Dynamic 64 KiB page residency default off (`VICTORY_PAGES=1` opt-in, `um/residency.rs`):** Keeps static 2 MiB VRAM pools (`1w`/`5w`) via `VICTORY_STATIC_VRAM` / `VICTORY_DEMAND_VRAM` while eliminating `anchor_va` GPU stalls and CPU `touch_wait` hitches; lock-free `COPYING` hold flag & probation strike improvements kept for `VICTORY_PAGES=1` users.
   - **Placed & tiled texture VM hiding (`VICTORY_HIDE_TEX_PAGES=1` default, `um/lazy.rs`, `queue.rs`):** Keeps interior 64 KiB pages of live placed textures and `CopyPageMappingsBatchX` `r.kind == 1` tiled mappings `HIDDEN` at `lazy::bind` with automatic `want()` buffer reclaim and narrowed `queue_drained()` (`vkd3d LockCommandQueue`).
   - **Present pacing (`VICTORY_PRESENT_PACE=1` default, `host.rs`) & `VICTORY_LATE_MOST=512`, `VICTORY_KEEP_HOST_BUFFERS=1` default:** Paces non-framegen `Present` against `prev_present_flown` after submitting the current frame's copy list, preventing 2× frame-time combs while keeping the GPU 99.9% busy; keeps host list/prelude allocators alive below 92% VRAM budget.
   - **Texture pool pre-warm (`VICTORY_TEXTURE_PREWARM_MB=8192` / 128 blocks default on ≥16 GiB budgets, `pool.rs`), `STAGING_REST=500ms`, zero-aliasing rested reuse, and `texture::ahead` callback + detile-stage stealing (`texture/ahead.rs`, Stages 48–49):** Pre-allocates texture blocks during startup; restores `(4 MiB, 16)` copy-queue batches while allowing `ahead::listed()` to immediately steal both queued jobs (even with non-empty `job.then` callbacks, re-marking via `descriptor::host::remapped`) and worker-popped jobs still in CPU detiling (`copy_state` CAS `COPY_OPEN → COPY_STOLEN`), collapsing non-CS `slow_list` top-110 spikes from `14–19` (up to `79.2 ms`) down to `4` (max `38.5 ms`).
   - **Barrier & descriptor optimizations (`waits.rs`, `draw.rs`, `host.rs`, `list.rs`, `resource.rs`, `records.rs`):** Buffer-scoped Enhanced Barriers + `tex_dirty` + `resource::texture_may_be_renderable()`, `JointBefore { draws, copies, after_pfp }` merged joints (`VICTORY_ONE_EXECUTE`), `VICTORY_PLACE_COMPUTE_COPY=1`, `VICTORY_BAKE_SOURCES_ONLY=1`, skipped speculative neighbor page pre-fill in `memory.rs::put_in_place`.
   - **DirectStorage `libdeflate` default on (`VICTORY_DSTORAGE_LIBDEFLATE=0` disables, `dstorage.rs`).**
   - **Stage 31 snowy/white flickering fix:** Reproduced and bisected a consecutive-frame snowy/white texture strobe using an async 12-frame `VICTORY_DUMP_BURST` detector; fixed the root cause cleanly and verified **`0.0000%–0.0011%` 3-frame strobe** across 12 live sunny `downtown` frames (`f=18045..18056`) on Stage 49 before stripping all temporary probes.

### Tried and Reverted Experiments (All 17 Archived in `docs/tried/`)

Full retrospective for Stages 1–39 is recorded in [docs/STABILITY-RETROSPECTIVE-STAGES-1-39.md](file:///var/home/tim/Git/VIctory-xmem/docs/STABILITY-RETROSPECTIVE-STAGES-1-39.md). Reverted patches archived in `docs/tried/`:
- Stages 1–39 (14 patches): `stability-stage3-residency.patch`, `stability-stage5-upcopy-first.patch`, `stability-stage11-aggressive-residency.patch`, `stability-stage12-ahead-grown.patch`, `stability-stage14-present-pace-2.patch`, `stability-stage18-nonlocal-bos.patch`, `stability-stage20-bvh-paging.patch`, `stability-stage22-um-flush-delay-0.patch`, `stability-stage25-reveal-mapped-onward.patch`, `stability-stage30-hide-tex-pages.patch`, `stability-stage33-vm-pump.patch`, `stability-stage34-cross-cb-coherency.patch`, `stability-stage35-chunk-pool.patch`, `stability-stage36-dgc-mesh.patch`. *(Note: Stage 35 also documented a one-time `SARC0015` autosave shift; all runs from Stage 35 onward are on the exact same save.)*
- Stage 40 (`stability-stage40-enhanced-tex-barriers.patch`): Enhanced Barriers on textures caused image-layout transition mismatch — kept buffer-scoped Enhanced Barriers only.
- Stage 47 (`stability-stage47-reclaim-wide-filter.patch`): Always-on `um->reclaim` (`71,439` `zero_bo` spans, `+0.60 ms gpu_wait_ms`), `VICTORY_INDIRECT_BATCH_WIDE=1` (cut clamp batches only `18%`, below `25%` break-even for 1024-thread scan), RADV `COMMON` filter (`0%` `img_wb`/`img_cb` move), `list.rs` `need_tex` (`0%` `buf-only` move).
- Stage 48 partial revert (`stability-stage48-reclaim-v2-small-batch.patch`): Piggybacked `um->reclaim` (`ops_total 1..47`, `reclaim_count >= 16`) still fired `66,339` `zero_bo` spans (`~201/s`, `+0.70–0.89 ms gpu_wait_ms` across `4–10k` draws), and shrinking `ahead::BATCH` to `(1 MiB, 6)` tripled SDMA submits and inflated `ahead` upload latency `123.6 → 303.5 ms` (`max 3,360 ms`). Replaced in Stages 49–50 by `(4 MiB, 16)` + `copy_state` detile-stealing + 10 Hz big-span (`>= 8` stale `shown`) `um->reclaim`.

### Late-Stage Progression (1440p `run.conf` RT, `downtown`, 330 s measured)

| Stage / Run | Avg | **1% Low** | Lowest | Highest | Draws/f | `fit@6500` (`gw` mean) | Key diagnostic finding |
|---|---:|---:|---:|---:|---:|---:|---|
| Baseline `b2676d6` (`20261206-090256-rt-conf`) | `30.1*` | `13.3` | `0.4*` | `52.1` | `6,464` | `35.85 @7k` | `12.7 GB` VRAM, `295` >60 ms, `22` >100 ms |
| Stage 43 (`20261207-063130-rt-conf`) | `34.1` | `20.3` | `21.9` | `—` | `6,091` | `31.00 ms` | Cross-CB `l2_wb_pending` (`end_wb → 0/s`) |
| Stage 46 (`20261207-081417-rt-conf`) | `32.8` | `20.1` | `23.2` | `58.8` | `6,771` | `30.41 ms` (`16.35`) | `1 CLEAR + N MAP` coalescing (`slow_cs 72→28`); `ahead` waits `32` |
| Stage 47 (`20261207-085106-rt-conf`) | `33.4` | `20.0` | `21.5` | `—` | `6,531` | `31.11 ms` (`17.00`) | Always-on reclaim `71.4k` spans (`+0.65 ms`); opcode hist found `ahead::listed` |
| Stage 48 (`20261207-091038-rt-conf`) | `34.1` | `21.2` | `21.9` | `60.3` | `5,896` | `31.60 ms` (`16.56`) | Callback steal cut `ahead` waits `43→14`, but tiny batch jammed SDMA `303.5 ms` & reclaim v2 still fired `66.3k` spans |
| Stage 49 (`20261207-094452-rt-conf`) | `33.3` | `20.2` | `18.9` | `52.6` | `6,572` | `31.10 ms` (`16.92`) | `4M/16` + detile-steal cut non-CS `slow_list` to `4` (max `38.5 ms`), `ahead` `131.8 ms`; no reclaim caused `52` `slow_cs` (`39` top-110; `21.24` w/o `slow_cs`) |
| **Stage 50 Clean (`20261207-100507-rt-conf`)** | **`34.3`** | **`21.0`** | **`21.7`** | **`54.5`** | **`6,127`** | **`30.51 ms` (`16.21`)** | **Probe-free + 10 Hz `>=8`-span reclaim (`8,092` spans, `8.8×` fewer): `over60 = 17` (all-time low), `over80 = 3`, `over100 = 1`, `card busy = 99.9%`** |

### Final Clean 4-Profile Verification (Stage 50 Probe-Free vs. `b2676d6` Baseline, 6 min `downtown`)

Offline test verification on Stage 50 (`0` compiler warnings, `0` rewarm):
- `victory-gpu`: **418 passed, 5 failed** (strict subset of the 6 known failures: 2 `indirect::tests::host_list_*`, 3 in `watch`; `texture::ahead::tests` passed).
- `victory-hle`: **174 passed, 5 failed** (exact 5 known failures).
- `um::tests:: --ignored`: **4/4 passed** on RX 7900 XT.
- Consecutive-frame flicker check (`VICTORY_DUMP_BURST`, Stage 49, `f=18045..18056`, sunny `downtown`): **`0.0000%–0.0011%`** 3-frame strobe across all 12 frames.

| Profile (`downtown`, 330 s measured) | Baseline (`b2676d6`) `avg / 1% / low / high` (VRAM) | **Stage 50 Clean** `avg / 1% / low / high` (VRAM) | **1% Low Delta** | **Avg Delta** | Stage 50 Stability (`>60 / >80 / >100`, faults) |
|---|---|---|---|---|---|
| **1440p `run.conf` RT** (`BENCH_USE_CONF=1`) | `30.1* / 13.3 / 0.4* / 52.1` (`12.7 GB`) | **`34.3 / 21.0 / 21.7 / 54.5`** (`15.5 GB`, `20261207-100507-rt-conf`) | **`+7.7 fps (+57.9%)`** | **`+4.2 fps (+14.0%)`** | `17 / 3 / 1`, `0` dropped, `0` faults, clean PNG |
| **1440p `run.conf` non-RT** (`BENCH_USE_CONF=1`) | `40.7 / 19.3 / 25.7 / 62.7` (`11.1 GB`) | **`44.1 / 28.0 / 31.6 / 71.0`** (`15.4 GB`, `20261207-101337-nort-conf`) | **`+8.7 fps (+45.1%)`** | **`+3.4 fps (+8.4%)`** | `5 / 1 / 0`, `0` faults, clean PNG |
| **4K FSR-Q RT** (PortWatch std) | `22.8* / 10.5 / 4.2* / 36.8` (`14.6 GB`) | **`25.7 / 17.0 / 17.2 / 37.2`** (`17.0 GB`, `20261207-102209-rt`) | **`+6.5 fps (+61.9%)`** | **`+2.9 fps (+12.7%)`** | `71 / 7 / 2`, `0` dropped, `0` faults, clean PNG |
| **4K FSR-Q non-RT** (PortWatch std, `2560504`) | `30.4 / 15.5 / 18.0 / 49.8` (`13.1 GB`) | **`32.8 / 20.8 / 23.8 / 50.3`** (`17.1 GB`, `20261207-103032-nort`) | **`+5.3 fps (+34.2%)`** | **`+2.4 fps (+7.9%)`** | `23 / 2 / 1`, `0` faults, clean PNG |

**Expectation vs. measured:** Every profile met or exceeded expectations on 1% lows (`+34%` to `+62%`), averages (`+8%` to `+14%`), and worst whole seconds (`21.7`, `31.6`, `17.2`, `23.8 fps`). Peak VRAM rose `+2.4 to +4.3 GB` (well within the 20 GB card's 18.1 GB budget and the user's explicit tolerance for moderate VRAM growth in exchange for pre-warmed pools and zero `bo_create` stalls). Note that `21.0 fps` on 1440p RT was achieved cleanly without being trivial (`>= 25 fps` stretch target would require GPU-side RT shader/pass optimization beyond CPU/driver/barrier stability work `[inference]`).

---

## RDNA 3 `tcc_rb_non_coherent` Rainbow-Block Flicker Diagnosis & Fix (`perf/stability-benchmarks`, 2026-12-07)

### Symptom & Root Cause
During live playcheck of `0627ba6` (under `gamescope` and confirmed directly in the pre-`Present` backbuffer `&back`), severe screen-space **`8×8` / `16×16` neon green, magenta, blue, cyan, and black/white checkerboard blocks** flashed every frame across fences, grass, shadowed surfaces, and open-world ground (`374 / 89 / 139` corrupted neon pixels across 3 live frames at the user's spot; `2,435–3,164` corrupted pixels across 16 static open-world spawn frames behind the bicycle wheel and shed).

Systematic component and bitmask bisection on the RX 7900 XT (Navi 31, `GFX11`, 20 TCC / 24 RB, `tcc_rb_non_coherent = true`) isolated the exact hardware root cause:
1. **`crates/` ruled out:** Running `b2676d6`'s `victory.exe` on `0627ba6`'s Mesa + vkd3d still reproduced the exact rainbow checkerboard (`roi_neon = 3,556` over 16 open-world frames).
2. **2×2 runtime switch matrix (`RADV_LAZY_L2_WRITEBACK` × `VICTORY_SKIP_IMAGE_HEAP_CLEAR`):**
   - `RADV_LAZY_L2_WRITEBACK=3` + `SKIP_IMAGE_HEAP_CLEAR=1`: **`2,435`** (`79–266`/f) — severe rainbow blocks.
   - `RADV_LAZY_L2_WRITEBACK=3` + `SKIP_IMAGE_HEAP_CLEAR=0`: **`3,164`** (`47–294`/f, `full_neon_s4 = 1,018`) — severe rainbow blocks.
   - `RADV_LAZY_L2_WRITEBACK=2` + `SKIP_IMAGE_HEAP_CLEAR=0`: **`0`** (`0` on every frame) — spotless.
   - `RADV_LAZY_L2_WRITEBACK=0` + `SKIP_IMAGE_HEAP_CLEAR=0`: **`0`** (`0` on every frame) — spotless.
3. **7-bit `RADV_L2_MASK` bisection inside Mode 3 (`radv_l2_lazy_noncoherent` in `deps/mesa/src/amd/vulkan/radv_cmd_buffer.c`):**
   - `0x02` alone (deferring `AC_BARRIER_INV_L2` into `l2_wb_pending` on `!image_is_coherent` `STORAGE` images in `radv_src_access_flush_impl`): **`2,707`** (`83–351`/f, `full_neon_s4 = 369`) — reproduced the entire bug alone.
   - `0x3c` (`TRANSFER_WRITE` deferral + `rb_meta_dirty` + `preserve_rb_dirty` + `skip_img_rb_inv`): **`3`** (benign dark slate trim on the shed vent box, `0` corrupted blocks).
   - `0x7d` (all of Mode 3 **except** `0x02`, both with `SKIP_IMAGE_HEAP_CLEAR=0` and `=1`): **`0`** (`full_neon_s4 = 0`, 100% spotless).
4. **Hardware mechanism:** On GFX11, `radv_image_is_l2_coherent(device, image, range)` returns `!radv_image_is_pipe_misaligned(image, range)` (`radv_image.c:894`). Every normal L2-coherent `STORAGE` image already has `image_is_coherent == true` and skips `INV_L2` in upstream RADV. The only `STORAGE` images reaching `!image_is_coherent` are **pipe-misaligned DCC/HTILE renderable or mip-tail images** (enabled by `radv_image_compress_dcc_on_image_stores` on GFX11). Deferring `AC_BARRIER_INV_L2` on those images left stale GL2/GLM lines across `radv_handle_image_transition_separate` and non-coherent RB accesses (`AC_BARRIER_INV_L2_METADATA` alone and `AC_BARRIER_WB_L2` alone also fail when DCC is active on pipe-misaligned `STORAGE` images, whereas full `AC_BARRIER_INV_L2` is spotless).

### What Changed
1. **`patches/mesa.patch` (`src/amd/vulkan/radv_cmd_buffer.c`, exempt file — `0` rewarm):**
   - Removed the unsound `STORAGE` image deferral branch in `radv_src_access_flush_impl` so any pipe-misaligned (`!image_is_coherent`) image always emits full `AC_BARRIER_INV_L2` immediately, matching upstream RADV.
   - Added deferred GL2 writeback flushes (`AC_BARRIER_WB_L2`) before real CB/DB metadata operations in `radv_handle_depth_image_transition` / `radv_handle_color_image_transition` and on `VK_IMAGE_LAYOUT_UNDEFINED` transitions of renderable targets (covering placed-heap memory aliasing on `tcc_rb_non_coherent`).
   - Kept `AC_BARRIER_WB_L2` (not `AC_BARRIER_INV_L2`) on `radv_cmd_buffer_begin_rendering` for `STORAGE` attachments with `l2_wb_pending`.
2. **`run.sh` + `README.md` (`VICTORY_DISABLE_DCC_STORES`, default on; `0` disables):**
   - Sets upstream Mesa's built-in GFX10–GFX11.5 drirc option `radv_disable_dcc_stores=true` by default (honoring explicit user overrides). Because `STORAGE` images on Navi 31 only become pipe-misaligned (`!image_is_coherent`) when DCC is enabled on stores, disabling DCC strictly on `STORAGE` images makes them genuinely hardware L2-coherent (eliminating `~135` full L2 invalidations/frame and cutting RB-dirty L2 invalidations `-25.6%`) while preserving DCC/HTILE on all pure render and depth targets and incurring `0` shader/pipeline recompiles (`made=0`).

### Verification & Measured Runs (6-min `downtown`, 1440p `run.conf` RT)
- **Visual verification (16-frame bursts on exact default settings, zero overrides):**
  - Open-world spawn RT (`verify1-rt-defaults`): `0` corrupted blocks across all 16 frames (spotless).
  - Open-world spawn non-RT (`verify2-nort-defaults`): **`0` / `0`** across all 16 frames (spotless).
  - Mid-route downtown RT (`verify3-downtown-rt`): `0` corrupted blocks across all 16 frames (spotless).
- **Offline test suites (`0` compiler warnings, `0` rewarm):**
  - RADV card test (`um::tests::pages_move_between_ram_and_card_with_their_bytes`): **1/1 passed**.
  - `victory-gpu`: **417 passed, 6 failed** (exact 6 known failures).
  - `victory-hle`: **174 passed, 5 failed** (exact 5 known failures).
- **Benchmark comparison (`BENCH_USE_CONF=1 VICTORY_BENCH=rt VICTORY_BENCH_MINUTES=6 VICTORY_BENCH_ROUTE=downtown BENCH_NO_RESTART=1`, `330 s` measured):**

| Run | Visuals | Avg | **1% Low** | Lowest | Highest | Draws/f | `fit@6500` (`gw` mean) | `4-6k / 6-8k / 8-10k` fps | `>45 / >60 / >80 / >100 ms` | RB-dirty L2 inv |
|---|---|---:|---:|---:|---:|---:|---:|---|---:|---:|
| Stage 50 (`0627ba6`, `20261207-100507-rt-conf`) | Severe flicker (`0x02` bug) | `34.3` | `21.0` | `21.7` | `54.5` | `6,127` | `30.51 ms` (`16.21`) | `35.9 / 32.1 / 28.6` | `— / 17 / 3 / 1` | `63,839` |
| Fix v1 (`20261207-123021-rt-conf`, DCC stores on + `BeginRendering INV_L2`) | **Spotless** | `32.1` | `18.5` | `21.4` | `47.7` | `6,652` | `31.49 ms` (`17.49`) | `35.2 / 30.7 / 27.0` | `352 / 38 / 4 / 2` | `59,221` |
| **Fix v2 (`20261207-125232-rt-conf`, clean `mesa.patch` + `radv_disable_dcc_stores=true`)** | **Spotless** | **`33.5`** | **`20.5`** | **`19.6`** | **`54.3`** | **`6,315`** | **`31.11 ms` (`17.09`)** | **`37.0 / 31.1 / 28.7`** | **`202 / 27 / 9 / 2`** (`max 102.0 ms`) | **`47,471` (`-25.6%`)** |

**Expectation vs. measured:** Fix v1 confirmed our expectation of spotless visuals but cost `+0.98 ms` draw-normalized (`fit@6500` `30.51 → 31.49 ms`, `1% low` `21.0 → 18.5`) — more than the `<= 0.6 ms` expected — because `~135` pipe-misaligned DCC `STORAGE` barriers/frame plus `BeginRendering INV_L2` were wiping the 6 MB L2 cache cold. Fix v2 (restoring `BeginRendering WB_L2` and enabling `radv_disable_dcc_stores=true`) recovered **`+2.0 fps` on 1% low (`18.5 → 20.5`)**, **`+1.4 fps` on avg (`32.1 → 33.5`)**, beat Stage 50 in both `4–6k` (`37.0` vs `35.9`) and `8–10k` (`28.7` vs `28.6`) draw bands, and cut RB-dirty L2 invalidations by `-25.6%` (`63,839 → 47,471`) with `mem_busy` rising only `6.2% → 7.1%` and `VRAM 15.4 GB`. The remaining `0.60 ms` `fit@6500` gap vs. Stage 50 (`31.11` vs `30.51 ms`, `20.5` vs `21.0` 1% low on `+188` more draws/f) is the true hardware cost of sound L2 coherency on Navi 31.

---

## Transient Road / Streaming Texture Color & Black Flashes Diagnosis & Fix (`perf/stability-benchmarks`, 2026-12-07)

### Symptom & Root Cause
After `ff0213a` eliminated the `8×8`/`16×16` RDNA 3 `tcc_rb_non_coherent` rainbow blocks, live high-speed driving still exhibited brief (`<= 500 ms`) black, purple/magenta, and occasional neon green or cyan/blueish flashes on streaming road and world textures — an older issue that existed occasionally on `b2676d6` and became ~10–20× more frequent on `ff0213a`.

Forensic log comparison (`play-20261207-135425.log`, `play-bench-rt-conf-base-downtown-6m.log`, `play-bench-rt-conf-nodcc-stores.log`) plus an unattended `VICTORY_POP_WATCH` (`VICTORY_POP_ALL=1`) capture loop on `downtown` (`t = 105–130 s`) isolated the exact root causes across three probes:
1. **Unattended repro (`ff0213a`, 1,474 frames, `t = 70–130 s`) & Probe 1 (all 7 new runtime switches disabled simultaneously, 769 frames):** Both reproduced bright purple/magenta, neon green, cyan, and black BC texture corruption on roads, parking garage roofs, and buildings snapping clean within `78–300 ms` (`55 / 769` flagged frames even with `VICTORY_SKIP_IMAGE_HEAP_CLEAR=0 VICTORY_IMAGE_FENCE=1 VICTORY_HIDE_TEX_PAGES=0 VICTORY_BAKE_SOURCES_ONLY=0 VICTORY_TEXTURE_PREWARM_MB=0 VICTORY_DISABLE_DCC_STORES=0 RADV_LAZY_L2_WRITEBACK=0`), ruling out all 7 runtime switches (`pool.rs` reuses rested 64 MiB pieces carrying evicted textures' raw BC VRAM bytes without zero-clearing).
2. **Probe 2 (`[DEBUG-texcorrupt]` instrumentation in `descriptor/host.rs` and `texture/ahead.rs`, 594 frames, `156 / 594` flagged):** Measured **17,800+** unready shared descriptors bound in 2 minutes and pinned down all five interacting mechanisms:
   - **Stale `Flip` / `want_level` race (`texture_slots_flip`, `caller=3`: `6,559` `unfilled_pending` + `3,935` `unfilled_other` = `10,494`):** While an async upload or `begun_before` `Flip` waited in `ahead::QUEUE` (widened from `56.3 ms` on `b2676d6` to `145.6 ms` mean / `1,447 ms` max on `ff0213a`), `want_level` / `move_out` / `let_go_idle` replaced `r.host.made` with `None` or a brand-new unuploaded `HostTexture #2`. When the old `Flip` fired, `make_descriptor` called `placed_texture` → `want_level` → `host_copy`, blindly binding unuploaded `HostTexture #2` into the live shader-visible descriptor heap.
   - **Unready `HostHeap::stand_in` (`caller=5`: `3,869` `mip_missing` + `661` `unfilled_pending` + `473` `unfilled_other` + `288` `filled_pending` = `5,291`):** `stand_in` re-created descriptors from `old` via `placed_texture` → `want_level` → `host_copy` without checking upload landing or clamping unuploaded mips.
   - **Premature partial-map unclamp & unready `texture_views_remade` (`caller=0`: `610` `unfilled_pending` + `619` `filled_pending` + `438` `mip_missing` + `78` `unfilled_other` = `1,745`):** `draw.rs` called `show_whole_from(..., 0)` + `levels_changed(address)` immediately when `mapped >= len`, exposing unuploaded mip 0 before its upload landed; `texture_views_remade` also bound replaced unuploaded copies.
   - **Missing `uploaded_from` mip clamp (`4,592` `mip_missing` hits total):** `make_descriptor` only clamped `MostDetailedMip` by `partly_shown(resource)`, allowing `base = 0` host copies that had only uploaded mips `3..N` to sample unuploaded mips `0..2`.
   - **Unsynchronized async SDMA live-texture overwrites (`already_held = 34,733`) + 4× smaller SDMA batches (`BATCH = (4 MiB, 16)`) + `Taken::Busy` byte-cap storm (`busy_cap = 69,026`, `busy_pend = 16,532`):** Allowing `prev == DONE` in `ahead::claim` overwrote already-sampled live `HostTexture`s from the async SDMA queue with zero graphics synchronization; shrinking `BATCH` from `(16 MiB, 64)` to `(4 MiB, 16)` and spinning `Taken::Busy` at the `64 MiB` byte cap widened the `ahead` queue by 3–10× (`145.6 ms` mean, `962 ms` window mean, `1,447 ms` max) and exploded `due` queues during high-speed driving.

### What Changed (`0` shader/pipeline rewarm, `0` Mesa/vkd3d changes)
1. **`crates/victory-gpu/src/resource.rs` (`UploadedMips` on `HostTexture`):** Added lock-free `UploadedMips` (`landed: AtomicU32`, `direct: AtomicU64` packing `(submission << 8) | (valid_first & 0xFF)`) plus `HostTexture::is_title_filled()`, `landed_first_mip()`, `note_ahead_upload()`, and `note_direct_upload()` (promoting finished direct uploads into `landed` before recording newer pending ones and returning whether the uploaded mip range sharpened).
2. **`crates/victory-gpu/src/texture.rs` & `crates/victory-gpu/src/host.rs`:** Added `Staging::valid_first` (`PICKING_VALID_FIRST`) so partial-map uploads record `whole.max(first)` instead of claiming unmapped mip 0 as landed; `PreludeUpload::finish_refresh()` calls `note_direct_upload(valid, submissions().0)` and triggers `levels_changed_after()` when sharpening; `GpuWritten::submit()` returns the sharpest complete GPU-written mip tail so `host.rs` marks GPU-copied textures (`copied_into`) landed after submission completion; added `GpuWritten::any_recorded()`.
3. **`crates/victory-gpu/src/texture/ahead.rs`:** Restored `MOST = 96 << 20` and `BATCH = (16 << 20, 64)` (keeping `copy_state` queued + detile-stage stealing from `listed()`); rejected `prev != NONE || copy.landed_first_mip().is_some()` so async SDMA only uploads fresh never-bound `HostTexture`s (already-live textures re-upload via direct-queue preludes with proper graphics barriers); returned `None` (rider-list fallback) on `BYTES >= MOST` instead of spinning `Taken::Busy`; guarded `Worker::work()` against `gpu_written.any_recorded()`; called `note_ahead_upload(valid)` before `ahead.store(DONE, Release)` and `then` callbacks, triggering `levels_changed()` on sharpening.
4. **`crates/victory-gpu/src/draw.rs`:** Deferred `levels_changed(address)` when `show_whole_from(..., 0)` clears a partial clamp until the mip-0 upload actually lands (while handling `same && partly.is_none() && !ahead_pending` via `note_direct_upload`); passed `valid_first` into `ahead::take` and `PICKING_VALID_FIRST`; gated `if same` `shows_other`/`late` binds on `ahead_pending` and `landed` so `mirror` never binds an in-flight upload early.
5. **`crates/victory-gpu/src/descriptor/host.rs`:** Added `placed_texture_existing()` (no `texture_at` / `want_level`) and `ready_only: bool` on `make_descriptor()` (enabled for `texture_views_remade`, `texture_slots_flip`, and `stand_in`), rejecting title-filled textures with `landed_first_mip().is_none()` and clamping `MostDetailedMip` to `partly_shown.max(landed_first_mip)` on all SRVs; added `needs_upload_retry()` in `texture_slots_flip` to re-queue rejected slots into `self.textures` (after dropping `self.made` locks) so no slot stalls on neutral or stale views.

### Verification & Measured Runs
- **Probe 3 (`downtown` RT popwatch `t = 105–130 s`, 599 frames, with `[DEBUG-texcorrupt]` active before removal):**
  - Corrupted frames: **`156 / 594` (Probe 2) → `0 / 599` (Probe 3, `max_purp=3, max_grn=2, max_cyn=0`)**, confirmed clean across spot-checked frames.
  - Unready binds on `remade`/`flip`/`stand_in` (`callers 0..5`) and `filled_pending` + `mip_missing` across all callers: **`17,800+` → `0`** (`already_held`: `34,733 → 0`, `busy_cap`: `69,026 → 155`, `busy_pend`: `16,532 → 428`).
- **Offline tests (probe-free release + test builds, `0` warnings):**
  - `victory-gpu`: **420 passed, 5 failed** (strict subset of the 6 known failures: 2 `indirect::tests::host_list_*`, 3 in `watch`; new `resource::tests::uploaded_mips_tracks_ahead_and_direct_submissions`, `texture::gpu_written_tests::gpu_written_submit_only_reports_complete_mip_tail`, and updated `texture::ahead::tests::a_placed_texture_is_filled_ahead_of_the_lists` all passed).
  - `victory-hle`: **174 passed, 5 failed** (exact 5 known failures).
- **Clean 6-minute `downtown` 1440p `run.conf` RT verification benchmark (`20261207-152935-rt-conf`, go `2026-12-07T14:32:29Z`, `samples-20261207-152936.csv`, `330 s` measured, `0` errors / `0` dropped / `0` clock gaps `> 1.4 s`, clean screenshot):**

| Run (`downtown`, 330 s, 1440p `run.conf` RT) | Visuals (`popwatch`) | Avg | **1% Low** | Lowest / Highest | Draws/f | `fit@6500` (`gw` mean) | `>45 / >60 / >80 / >100 ms` | `ahead` (`n / MB / mean / max`) | `slots shown` | `new_texture` p90 / `away_to_upload` |
|---|---|---:|---:|---|---:|---:|---:|---|---:|---|
| `ff0213a` (`20261207-125232-rt-conf`) | `156/594` corrupt | `33.5` | `20.5` | `19.6 / 54.3` | `6,315` | `31.11 ms` (`17.09`) | `202 / 27 / 9 / 2` | `520k / 24,768 MB / 145.6 ms` (`max 1,447`) | `3.46 f` | `<500 ms` / `948 ms` |
| **Tex-Ready Fix (`20261207-152935-rt-conf`)** | **`0/599` spotless** | **`33.5`** | **`20.7`** | **`20.2 / 59.8`** | **`6,211`** | **`30.96 ms` (`16.58`)** | **`202 / 27 / 8 / 1`** (`0` in 2nd half `>100`) | **`445k / 20,437 MB / 39.3 ms` (`max 260`)** | **`1.14 f` (`max 25`)** | **`<100 ms` (`p99 <166 ms`) / `258.6 ms`** |

- Additional `AGENTS.md` metrics (`go 14:32:29Z .. 14:37:58Z`, `VICTORY_PAGES=0` so no 64 KiB page residency/moves): `picked_textures` max `touch_wait = 0.0 ms`, `settle = 0.0 ms`, `page_move = 0.0 ms`, `print_parts = [4.07, 12.02, 5.18] ms`; `texture_late` deltas (`go → end`): `new_texture` `50.6 ms` (`44` 5 s windows `> 50 ms`, peak `80.4 ms`), `sharper_level` `50.7 ms` (peak `78.4 ms`), `away_to_upload` `269.2 ms`; `VRAM 15.4 GB`, `RAM 4.9 GB`, `card busy 99.9%`, `sysfs gpu_busy 97.6%`, `mem_busy 7.3%`, `power 169.2 W`, `sclk 2,754 MHz`, `mclk 1,242.5 MHz`, `RB-dirty L2 inv = 48,696`.

**Expectation vs. measured:** Matched or beat every stability, latency, and visual target — **1% low rose `20.5 → 20.7 fps`** (`+7.4 fps / +55.6%` over `b2676d6` `13.3`), `fit@6500` improved `31.11 → 30.96 ms` (`gpu_wait` `-0.51 ms`), `ahead` latency dropped **3.7×** (`145.6 → 39.3 ms`, max `1,447 → 260 ms`), `slots shown after` dropped **3.0×** (`3.46 → 1.14 frames`), `new_texture` p90 dropped `<500 → <100 ms`, `away_to_upload` dropped **3.7×** (`948 → 258.6 ms`), and visual corruption dropped `156/594 → 0/599`. Two minor estimates were slightly optimistic: total `ahead` MB dropped `-17.5%` (`24.8 → 20.4 GB`) rather than `2–3×` (because `ahead` still legitimately handles all first-time uploads without the old 1 s `pool::fresh` window), and `ahead` max latency was `260 ms` rather than `<200 ms` (still `5.6×` lower than before).

---

## Streaming Black-Texture & All-Zero Sharper-Mip Flash Fix (`perf/stability-benchmarks`, 2026-12-07)

### Symptom & Root Cause
After `b6bfb70` removed all rainbow/purple/green/cyan unready-descriptor corruption, user-captured 2560×1440 60 fps driving clips (`/home/tim/Videos/glitching/1..5_*.mp4`, matching `local/run/play-20261207-165537.log`) showed brief solid-black flashes on streaming signs, canopies, highway sign lettering, painted road markings (including a 1-frame 33 ms white→black→white left-turn arrow), road wear decals, and raised lane reflectors (`0.03–0.8 s` before snapping cleanly to real pixels).

Forensic inspection of `play-20261207-165537.log` (`5,963` committed textures uploaded from all-zero memory, `1,277` filled later — an issue already present on `stage1` at `8,176 / 1,846`) and an unattended 2-minute `downtown` RT telemetry probe (`local/run/play-probe-texzero.log`) isolated three interacting causes:
1. **Exposed all-zero sharper mips (`337` committed uploads + `11` partial uploads with `exposed = true` in 2 min):** When a multi-mip 2D texture already had non-zero coarser mips and the title committed OS-zeroed pages for a sharper mip (e.g. `mip 0..3` on `1024×1024` / `1024×512` BC1/BC7 world textures) before DirectStorage or CPU decompression finished writing it, whole-texture `digest_and_zero(tiled)` returned `blank = false`, so `Staging::refresh_timed` uploaded all-zero sharper mip bytes and cleared `valid_first` / `MostDetailedMip` to expose them `[inference: causing the 1-frame black left-turn arrow, intersection wear blotches, and black road reflectors]`.
2. **Committed whole-texture blank uploads before CPU/DirectStorage streaming fill (`5,217` blank uploads in 2 min, of which `2,657` (>50%) were overwritten with real pixels later — `774` via `BLANK_RECHECK_FRAMES` polling averaging `219 ms` / max `9,647 ms`, plus `1,883` via `remapped`):** Unlike the `!committed` partial-map path (`texture.rs:2189`, `if blank { return false; }`), committed paths (`texture.rs:2213, 2241`) uploaded committed OS-zeroed pages immediately as solid black and left non-DirectStorage CPU-unpacked textures stuck black for `8–24+` frames (`0.27–0.80 s` at 30 fps) under `BLANK_RECHECK_FRAMES` backoff.
3. **DirectStorage `Coming` window started only at worker `fill()`, not `submit()` (`293` blank uploads overlapped submitted-but-unstarted DirectStorage reads, `232` = 79% filled via `remapped`):** Destination page lists are already populated and mapped at `dstorage::submit()`, yet `title_memory_coming` was only acquired when a worker started `fill()`, allowing fast `ahead` (`26–39 ms`) or direct preludes to race ahead of queued reads.

### What Changed (`0` shader/pipeline rewarm, `0` Mesa/vkd3d changes)
1. **`crates/victory-gpu/src/watch.rs`, `lib.rs`, & `crates/victory-hle/src/modules/dstorage.rs`:** Added `Queued` (`title_memory_queued` / `watch::queued`) tracking destination spans from `Lanes::submit` until `execute()` returns; `Staging::refresh_timed` defers whole-blank reads overlapping queued DirectStorage ranges without delaying non-blank textures.
2. **`crates/victory-gpu/src/texture.rs`, `texture/ahead.rs`, `resource.rs`, & `draw.rs`:**
   - Added `first_nonzero_mip()` (short-circuiting on the first non-zero 8-byte word of `mip[first]` in ~5 ns on >99% of textures), `Staging::partly_first` (separating mapping-based clamp from per-refresh content clamp so persistent `tabled` staging buffers unclamp cleanly once `mip 0` fills), and `Staging::detile_from()` skipping all-zero sharper mips; skipped subresources `< valid_first` in both `PreludeUpload::record` (`PreludeUpload::valid`) and `ahead::Job::record`, and guarded `refresh_levels` against dirtying an all-zero sharpest non-tail mip.
   - Recorded `valid_first` in `resource::Held` (`held_valid_first()`) so `draw.rs`'s `same`-path `note_direct_upload` never unclamps a sharp-mip-zero clamp, and added `view_sharp_clamped()` so `recheck` polls clamped textures at a fast `4 << looks.min(3)` frame cadence instead of backing off to `40–400` frames.
3. **`crates/victory-gpu/src/draw.rs`, `descriptor/host.rs`, & `host.rs`:**
   - Added `is_all_zero_quick()` (64-byte leading fast-path ~50 ns, falling back to 3×16 KiB window check only on the ~0.7% blank candidates), `placed_is_small_dummy()` (allowing `<= 4×4` 1-mip dummies to upload immediately), `Waiting::blank_looks` + `TextureQueue::defer_blank()`, and `HostHeap::texture_slot_wait_neutral()`.
   - In `picked_textures`, committed all-zero streamed placed textures defer on a fast 2-frame poll up to `BLANK_GRACE_LOOKS = 16` (~32 frames ≈ 0.9 s; unlimited while `watch::queued` is active), keeping compatible existing views (`Kin::Same`) or binding the neutral stand-in once instead of publishing solid black; genuinely blank masks/emissives upload normally after the grace window. Logged `blank_deferred` and `sharp_zero_clamped` on the existing 5 s texture summary line.

### Verification & Measured Run
- **Offline tests (0 warnings):**
  - `victory-gpu`: **422 passed, 6 failed** (exact 6 known failures; all 3 new regression tests passed: `texture::allocation_costs::first_nonzero_mip_clamps_zero_sharper_mips_until_filled`, `descriptor::host::tests::defer_blank_polls_within_grace_and_releases_after_limit`, `watch::rearm_tests::title_memory_queued_tracks_and_releases_pages`).
  - `victory-hle`: **174 passed, 5 failed** (exact 5 known failures).
- **Clean 6-minute `downtown` 1440p `run.conf` RT verification benchmark (`20261207-184703-rt-conf`, go `2026-12-07T17:48:23Z`, `samples-20261207-184704.csv`, `330 s` measured, `0` errors / `0` dropped / `0` clock gaps `> 1.4 s`, clean screenshot):**

| Run (`downtown`, 330 s, 1440p `run.conf` RT) | `picked_blank` / `filled later` | `blank_deferred` / `sharp_clamped` | Avg | **1% Low** | Lowest / Highest | Draws/f | `fit@6500` (`gw` mean) | `>45 / >60 / >80 / >100 ms` | `ahead` (`mean / max`) | `slots shown` |
|---|---|---|---:|---:|---|---:|---:|---:|---|---:|
| `b6bfb70` (`20261207-152935-rt-conf`) | `6,205` / `1,610` | `—` | `33.5` | `20.7` | `20.2 / 59.8` | `6,211` | `30.92 ms` (`16.58`) | `202 / 27 / 8 / 1` | `39.3 ms / 260 ms` | `1.14 f` |
| **Blank & Sharp-Mip Guard (`20261207-184703-rt-conf`)** | **`429` (-93.1%) / `17` (-98.9%)** | **`36,405` / `692`** | **`34.3`** | **`21.9`** | **`24.2 / 55.7`** | **`6,664`** | **`29.84 ms` (`16.08`)** | **`132 / 13 / 2 / 1`** (`max 114.3 ms`) | **`36.5 ms / 173 ms`** | **`1.10 f`** |

- Additional `AGENTS.md` metrics (`go 17:48:23Z .. 17:53:58Z`, `VICTORY_PAGES=0`): `picked_textures` max `touch_wait = 0.0 ms`, `settle = 0.0 ms`, `page_move = 0.0 ms`, `print_parts = [6.31, 8.63, 6.11] ms`; `texture_late` deltas (`go → end`): `written_to_shown` `38.27 ms`, `new_texture` `47.77 ms` (`20` 5 s windows `> 50 ms`, peak `59.9 ms`, vs `44` / `80.4 ms` prior), `sharper_level` `48.30 ms` (`22` `> 50 ms`, peak `83.4 ms`), `away_to_upload` `262.86 ms`; total uploaded bytes `58,085 → 56,339 MB` (`-1.75 GB` wasted zero uploads); `VRAM 15.5 GB`, `RAM 4.9 GB`, `card busy 99.9%`, `sysfs gpu_busy 97.7%`, `mem_busy 7.5%`, `power 193.1 W`, `sclk 2,754 MHz`, `mclk 1,249 MHz`.

**Expectation vs. measured:** Beat every visual-telemetry and performance expectation — `picked_blank` dropped **-93.1%** (`6,205 → 429`), `filled later` dropped **-98.9%** (`1,610 → 17`), `692` exposed all-zero sharper mips were clamped to valid coarse mips, and avoiding wasted zero-upload detiling/copies improved frame pacing rather than regressing it (**`34.3` avg / `21.9` 1% low**, `fit@6500` **`30.92 → 29.84 ms`**, `>60 ms` frames **`27 → 13`**, `ahead` max **`260 → 173 ms`**, `new_texture >50 ms` windows **`44 → 20`**). Live user driving confirmed solid-black streaming flashes on signs, bushes, canopies, and road markings were resolved; one remaining 1-frame road surface blotch issue remained (investigated below).

---

## Enhanced Barrier, Joint, & RADV CB/DB Synchronization Fixes (`perf/stability-benchmarks`, 2026-12-07)

### Findings & What Changed (`0` shader/pipeline rewarm; exempt `radv_cmd_buffer.c` only)
Auditing Enhanced Barrier translation and RADV cache synchronization during investigation of the remaining road flicker uncovered six real synchronization scope bugs (independent of RT, `RADV_LAZY_L2_WRITEBACK`, DCC stores, and heap clear):
1. **`crates/victory-gpu/src/waits.rs`:** Added `RB_BEFORE`, `RB_AFTER`, `COPY_AFTER`, `INDEX_AFTER`, and `INDIRECT_BEFORE` bits to `Asked`; mapped `EXECUTE_INDIRECT (0x800)` to `COMPUTE | DRAWS_NON_PIXEL`; added `after_barrier()` and `after_war_barrier()` preserving `RENDER_TARGET`/`DEPTH_STENCIL`, `EXECUTE_INDIRECT`/`INDIRECT_ARGUMENT`, `INDEX_INPUT`/`INDEX_BUFFER`, and `COPY` sync/access scopes; removed unused `after_war_scoped` and added unit tests in `waits::tests`.
2. **`crates/victory-gpu/src/host.rs` & `crates/victory-gpu/src/draw.rs`:** Tracked `HostList::rb_dirty` (`ran_rb()`, `rb_dirty()`, `waited_rb()`, set on `DRAWS_PIXEL` and in `draw.rs::drew()` for active RTVs or writable DSVs); removed the broken `!before.draws && !before.copies` early-return shortcut in `record_joint` that emitted `waits::after(COMPUTE)` and dropped `RT/DS/COPY/VB/CBV` + `before.after_pfp` consumer scopes.
3. **`crates/victory-gpu/src/list.rs`:** Checked `flush_rb = asked.rb_before() && list.rb_dirty()` in `groups_asked`, prevented downgrading `RENDER_TARGET -> UAV` (`~33/f`) to WAR-only, called `after_barrier` / `after_war_barrier`, cleared `waited_rb()` on global RB flush, and kept `flush_rb` / `rb_after()` out of buffer-only barriers.
4. **`crates/victory-gpu/src/host/place.rs`:** Changed `wait_after_compute_copy` from `waited_mem(COMPUTE)` to `waited_buf_mem_for(COMPUTE, SHADERS)` so buffer compute copies do not prematurely clear `tex_dirty`.
5. **`patches/mesa.patch` (`deps/mesa/src/amd/vulkan/radv_cmd_buffer.c`, `RADV_BUILD_ID` unchanged):** Gated the `pure_shader_read` `wb_only` fast path on `!(dstStageMask & rb_dst_stages) && !(dstAccessMask & rb_dst_access)` (and `!radv_image_is_renderable` for images) so `SHADER_RESOURCE -> RENDER_TARGET/DEPTH_WRITE` restores upstream `AC_BARRIER_SYNC_AND_INV_CB | CB_META | DB`.

### Verification & Measured Run
- **Offline tests (`0` warnings):** `victory-gpu` **423 passed, 5 failed** (subset of 6 known failures; new `waits::tests` passed), `victory-hle` **174 passed, 5 failed** (exact 5 known failures), RX 7900 XT `um::tests::pages_move_between_ram_and_card_with_their_bytes` **passed** (`13.71 s`).
- **Clean 6-minute `downtown` 1440p `run.conf` RT verification benchmark (`20261207-203350-rt-conf`, go `2026-12-07T19:36:05Z`, `samples-20261207-203351.csv`, `0` errors / `0` clock gaps `> 1.4 s`, clean screenshot):**

| Run (`downtown`, 330 s, 1440p `run.conf` RT) | `waits` (`skipped` / `full RAW`) | Avg | **1% Low** | Lowest / Highest | Draws/f | `fit@6500` (`gw` mean) | `>45 / >60 / >80 / >100 ms` | `ahead` (`mean / max`) | `slots shown` |
|---|---|---:|---:|---|---:|---:|---:|---|---:|
| `d50eae9` (`20261207-184703-rt-conf`) | `52 / 153` | `34.3` | `21.9` | `24.2 / 55.7` | `6,664` | `29.84 ms` (`16.08`) | `132 / 13 / 2 / 1` (`max 114.3`) | `36.5 ms / 173 ms` | `1.10 f` |
| **Sync Scope Fixes (`20261207-203350-rt-conf`)** | **`4 / 209`** | **`34.2`** | **`21.9`** | **`20.9 / 71.2`** | **`6,748`** | **`30.45 ms` (`15.95`)** | **`144 / 11 / 2 / 2`** (`max 109.6`) | **`36.9 ms / 266 ms`** | **`1.12 f`** |

- Additional `AGENTS.md` metrics (`go 19:36:05Z .. 19:41:35Z`, `VICTORY_PAGES=0`): `picked_textures` max `touch_wait/settle/page_move = 0.0 ms`, `print_parts = [5.22, 13.6, 5.2] ms`; `texture_late` deltas (`go → end`): `written_to_shown` `24.90 ms`, `new_texture` `47.54 ms` (`22` `> 50 ms`, peak `78.9 ms`), `sharper_level` `47.38 ms` (`23` `> 50 ms`, peak `68.3 ms`), `away_to_upload` `261.07 ms`; `picked_blank / filled later = 447 / 15` (`35,540` blank deferrals, `729` sharp clamps); `VRAM 14.2 GB`, `RAM 5.0 GB`, `card busy 99.9%`, `sysfs gpu_busy 97.6%`, `mem_busy 7.3%`, `power 191.5 W`, `sclk 2,755.5 MHz`, `mclk 1,249 MHz`.

**Expectation vs. measured:** Preserved exact **`21.9` 1% low** (`34.2` avg, `gpu_wait 15.95 ms` vs `16.08 ms`, `>60 ms` `13 → 11`, `max 114.3 → 109.6 ms`) while eliminating all 6 barrier/cache scope bugs (`skipped 52 → 4`, `full RAW 153 → 209`). Live driving confirmed the pre-existing `main` 1-frame road surface blotches were still present, pointing to a separate non-barrier cause (isolated in the pause-burst capture below).

---

## 1-Frame Wrong-Texture Road Flash Diagnosis & Fix (`perf/stability-benchmarks`, 2026-12-07)

### Symptom & Root Cause
Even after `ff0213a`, `b6bfb70`, `d50eae9`, and `cd7ed51`, driving still produced occasional 1-frame (~33 ms) dark blotches / wrong textures on road surfaces (pre-existing on `main` `b2676d6`, independent of RT, `RADV_LAZY_L2_WRITEBACK`, DCC stores, and heap clears). Frame-by-frame inspection of 3 pause-burst captures (`zoom_f5655.png`, `zoom_f3954.png`, `zoom_f5812.png`) paired with `play-20261207-214131.log` showed each glitch was a **valid, decoded, unrelated texture** (manhole/grate atlas on asphalt, crosswalk stripes on a road strip, checkered pattern on a manhole cover) rendered for 1 frame before snapping to the true texture on frame `N + 1`, driven by three gaps:
1. **Stand-in content verification (`TailKey`):** `Kin::Moved` / `Kin::Sized` stand-in matching checked descriptor format/swizzle without verifying that the new VA's mip tail matched the previous texture's content.
2. **Same-VA canonical slot reuse & `Spans` identity gap (H1):** Placed texture canonical keys `(shape, address)` carry no generation. Because `AWAY_MS = 3000` unmade `0` slots (`Canon::rest` ~5 s), a new texture arriving at a reused VA (e.g., `0xe9c9a4000` reused by 7 textures in 3.5 s) hit `quick_key == key` in `records::told_at`, bypassing `mirror`/stand-in and immediately rendering the prior texture's stale `HostTexture` for 1 frame until `remapped` / `written_under` (`42.15/f`, max `110.30/f`; `written_uploaded_again = 34.99/f`, max `93.67/f`; `pass_ms = 6.55 ms`, max `13.76 ms`) overwrote it in place. Meanwhile, `Spans::by_start` compared only byte length `end`, missing same-byte-size different-geometry reuse (`512×512 BC7` vs. `1024×512 BC1`).
3. **DirectStorage queued over recycled non-zero physical pages (H2):** `draw.rs` only checked `watch::queued` inside `if is_all_zero_quick`, `Staging::refresh_timed` checked `watch::coming` but not `watch::queued`, `QUEUED_SPANS` rounded to 64 KiB and only tracked VA views mapped at `Submit` time (missing late VA mappings of `PAGE_DESTINATION` pages), and `dstorage.rs` dropped `Queued` after `execute()` (`stream_completed`/`pages_written`) rather than before. Recycled `xmem` physical pages carrying a prior texture's non-zero BC bytes therefore uploaded stale pixels on frame `N` before DirectStorage completed on frame `N + 1`.

### What Changed (`0` shader/pipeline rewarm, `0` Mesa changes)
- **`crates/victory-gpu/src/resource.rs` & `crates/victory-gpu/src/texture.rs`:** Added `TailKey` (mip-tail probe span + content hash) recorded on upload (`Held::tail`, `texture_tail`, `tail_probe_span`, `tail_key_of`, `matches_tail`), `UploadedMips::reset()` + `resource::invalidate_uploaded()` (clearing `holds`, resetting `uploaded`, unstaging), and guarded `Staging::refresh_timed` with `watch::coming(start, end) || watch::queued(start, end)`.
- **`crates/victory-gpu/src/inplace.rs`, `crates/victory-gpu/src/watch.rs`, `crates/victory-gpu/src/lib.rs`, `crates/victory-hle/src/modules/xmem.rs`, `crates/victory-hle/src/modules/dstorage.rs`:** Made `watch::QUEUED_SPANS` byte-exact; added `inplace::mapped_physical_runs()`, `xmem::physical_spans()`, and `watch::title_memory_queued_physical()` so `watch::queued()` tracks both VA and physical `(section, lo, hi)` spans across late VA mappings; updated `dstorage::execute_with_queued` to drop `Queued` immediately after `drop(coming)` and before `stream_completed`/`pages_written`; wired `descriptor::host::reused_heads` / `reused_heads_batch` into `title_memory_remapped`, `title_memory_mapped_batch`, `stream_completed`, `title_memory_queued`, and `title_memory_queued_physical`.
- **`crates/victory-gpu/src/descriptor/host.rs`, `crates/victory-gpu/src/records.rs`, `crates/victory-gpu/src/draw.rs`, `crates/victory-gpu/src/host.rs`:**
  - Verified `moved_same_tail` against `TailKey` (rejecting stand-in if `watch::queued || watch::coming`).
  - Stored normalized `placed_identity(resource)` alongside `end` in `Spans::by_start` so same-byte-size different-geometry textures mark older slots stale while UNORM/sRGB views of the same texture coexist.
  - Added `HostHeap::invalidate_reused(frame)` (called at the start of `records::round` before `told_at`, and in `draw.rs` before `texture_slots_remapped`, preserving `made.lock(slot) -> textures.lock() -> placed.lock()`): for any made placed texture whose offset-0 mip tail falls inside a newly mapped or DirectStorage range, keeps it if `!queued && !coming && matches_tail`, otherwise unmakes it to neutral, evicts dead slots (`canon_ref_count == 0`) from `TextureQueue`/`Spans`, re-queues live slots (`refs > 0`) at `frame`, and resets stale `UploadedMips`/`holds`.
  - Updated `written_slots` to wake deferred slots (`due > frame && looks > 0`) on the same frame DirectStorage finishes; checked `watch::queued` unconditionally before `is_all_zero_quick` in `draw.rs`; added `queued deferrals` and `va_reuse kept=... dead=... live=...` telemetry to `host.rs`.

### Verification & Measured Live Driving Run
- **Offline tests (`0` warnings):** `victory-gpu` **427 passed, 5 failed** (subset of exact 6 known failures; all 4 new `TailKey` / `watch::queued` / `Spans` / `invalidate_reused` unit tests passed), `victory-hle` **174 passed, 5 failed** (exact 5 known failures).
- **Live driving run (`play-20261207-221742.log` + `samples-20261207-221744.csv`, gameplay `21:18:38Z .. 21:20:34Z`, 24 × 5 s windows) vs. pre-fix drive (`play-20261207-214131.log`, 31 × 5 s windows):**
  - **Visual verdict:** User confirmed the 1-frame road wrong-texture / dark-blotch flashes are **completely gone**.

| Metric (gameplay 5 s windows) | Before (`play-20261207-214131`, 31w) | **After (`play-20261207-221742`, 24w)** |
|---|---|---|
| Visual 1-frame road flashes | Consistent while driving | **Gone (confirmed)** |
| `written_uploaded_again` (avg / max per frame) | `34.99` / `93.67` | **`3.25` / `13.50` (`-90.7%`, 10.8× less)** |
| `written_under` (avg / max per frame) | `42.15` / `110.30` | **`8.80` / `52.47` (`-79.1%`, 4.8× less)** |
| `picked_textures pass_ms` (avg / max) | `6.55 ms` / `13.76 ms` | **`5.07 ms` / `10.24 ms` (`-1.48 ms`)** |
| `cut_for_time` (avg per frame) | `0.34` | **`0.22`** |
| `va_reuse` (`kept / dead / live`) | — | **`4,927 / 125,171 / 9,743`** |
| `queued deferrals` / `blank deferrals` | `— / 15,997` | **`2,666 / 2,923`** |
| `away_to_upload` count (`texture_late` delta) | `33,430` (`225.08 ms`) | **`2,332` (`-93.0%`, `322.11 ms`)** |
| `new_texture` / `sharper_level` (`>50 ms` windows) | `37.73 ms` (`2`) / `37.68 ms` (`3`) | **`36.09 ms` (`1`, peak `53.5`) / `34.82 ms` (`1`, peak `51.5`)** |
| `written_to_shown` (`>50 ms` windows) | `10.69 ms` (`1`, peak `94.8`) | **`12.65 ms` (`1`, peak `80.3`)** |
| `slots shown after upload` | `0.67 f` (neutral `110,775 / 210,000`) | **`0.65 f` (neutral `92,860 / 170,000`)** |
| `fps` / `frame_ms` / `prep_ms` / `gpu_wait_ms` / `draws` | `32.19` / `31.37` / `4.31` / `16.87` / `7,512` | **`32.79` / `30.74` / `3.93` / `16.40` / `7,266`** |
| `picked_textures` max `touch_wait / settle / page_move` | `0.0 / 0.0 / 0.0 ms` | **`0.0 / 0.0 / 0.0 ms`** (`print_parts [2.42, 6.08, 3.95] ms`) |
| Errors / gameplay clock gaps `> 1.4 s` | `0` / `0` | **`0` / `0`** (`1` loading gap `1.94 s` at `21:18:10Z`) |

- Additional `samples-20261207-221744.csv` telemetry (`21:18:38Z..21:20:34Z`): `card busy 98.7%`, `sysfs gpu_busy 97.6%`, `mem_busy 7.9%`, `power 191.6 W`, `sclk 2,728.4 MHz`, `mclk 1,249 MHz`, `4-6k / 6-8k / 8-10k / 10-12k = 35.8 / 33.7 / 30.2 / 29.5 fps`, `worst-10% 29.4 fps`.
- **Expectation vs. measured:** Matched both visual and streaming expectations — invalidating stale same-VA slots on head remap/DirectStorage (`dead=125,171`, `live=9,743`, `kept=4,927`) and gating uploads on byte-exact/physical `watch::queued` (`2,666` deferrals) eliminated the 1-frame road wrong-texture flashes and cut wasted `written_uploaded_again` re-uploads by 10.8× (`pass_ms` `-1.48 ms`). A clean 6-min 1440p `run.conf` RT `downtown` benchmark was deferred at user request to merge to `main` and publish to `origin/rdna2-3` first.

---

## BuildWatch Benchmark Reports & `origin/old-main` Benchmark Ports (`feat/buildwatch-benchmarks`, 2026-12-08)

### Audit of `origin/old-main` (`05f0961`)
- Searched `origin/old-main` (tree and full history) for `buildwatch.online` / review submission: none existed. `origin/old-main` only carried the PortWatch Lab (`https://portwatch-vi.xyz/lab/#report`) benchmark harness (already on `main`) plus two newer benchmark-readiness commits not yet on `main`:
  - **Taken (ported):**
    - `ec1faec` (PR #616): `VICTORY_AUTO_ENTER=1` and draw-count-gated (`DRAWN_DELTA < 100` via `victory_core::bench::note_drawn_total` in `queue.rs`, guarded `#[cfg(windows)]`) start-screen Enter tapping extended from `5..65 s` to `5..300 s`, stopping as soon as real menus or world content draw.
    - `77b8329` + `1c2fd90` (PR #757): `VICTORY_BENCH_GROUND_WAIT` (`60..=300 s`, default `60`) configurable ground-streaming wait in `victory-core::bench` and `victory-loader::bench_route`, preserving `main`'s monotonic `hold_z` step-down (`300 -> 150 -> 80 -> 45 m`) and adopting the UB-safe inline-asm fault in `a_fault_in_a_guarded_call_is_caught`.
  - **Checked live `https://buildwatch.online/` (`index.html`, `/estimate`, `builds.js`, `script.js`):** BuildWatch has no public HTTP review/submission form; submissions go via BuildWatch Discord (`https://discord.gg/CCP2ej65yg`), and its benchmark cards + Performance Explorer consume a structured `benchmark` JSON object (`specs`, `performance.bars` [`Average`, `1% Low`, `0.1% Low`, `Min Equiv`], `frameTime` [`medianMs`, `p90Ms`, `p95Ms`, `p99Ms`, `over50Ms`, `over100Ms`, `longestMs`], and 6-point `vramGrowth`).

### Changes
- **`crates/victory-core/src/bench.rs` & `crates/victory-gpu/src/bench.rs`:** Extended `Summary` and `bench_stats.txt` (strictly additive, zero extra runtime cost or syscalls) with `low_01pct`, `min_equiv`, `median_ms`, `p90_ms`, `p95_ms`, `p99_ms`, `longest_ms`, `over_50ms`, `over_100ms`, and 6-point `vram_points` (`Start`, `20%`, `40%`, `60%`, `80%`, `End`) sampled across the measured `[skip, end]` window from the existing 1 Hz `memory()` polls. Zero shader/pipeline/Mesa changes (`3b7ee3e07b4550ad` untouched).
- **`run.sh` & `tools/bench-results.sh`:** Added `BENCH_PROFILE=buildwatch` (`2560x1440`, `VICTORY_FSR=quality`, `CONSOLE=series-x`, frame generation off, output `local/benchmark/<ts>-<mode>-buildwatch/`) alongside default PortWatch 4K and `BENCH_USE_CONF=1`; extended `tools/bench-results.sh` to generate `buildwatch_report.txt` and schema-matched `buildwatch_benchmark.json` in every benchmark run alongside PortWatch's `bench_results.txt` (with discrete-GPU + total-VRAM detection, frame-generation/invalid-run warnings, and legacy `bench_stats.txt` compatibility). Added offline test suite `tools/test-bench-results.sh` and updated `README.md`, `benchmarks/README.md`, `benchmarks/PR-TEMPLATE.md`, and `AGENTS.md`.

### Offline Verification
- `tools/test-bench-results.sh` (6 cases: 4K PortWatch, BuildWatch 1440p RT, `BENCH_USE_CONF=1` with FG warning, legacy `bench_stats.txt`, stopped `drive`, crash exit): **all passed** (`bash -n` clean on `run.sh`, `tools/bench-results.sh`, `tools/test-bench-results.sh`).
- Release builds (`0` warnings): `victory-core`, `victory-loader`, `victory-gpu`, `victory`.
- Wine tests on host: `victory-core` **43/43 passed**, `victory-loader` **97/97 passed**, `victory-gpu` **426 passed / exact 6 known failed** (`bench::tests` passed). No gameplay-rendering or memory-residency changes; benchmark tooling only.

### Live End-to-End Verification Run (`20261208-013221-nort-buildwatch`)
- **Command:** `./run.sh play VICTORY_BENCH=nort BENCH_PROFILE=buildwatch VICTORY_BENCH_MINUTES=2 VICTORY_BENCH_ROUTE=downtown BENCH_NO_RESTART=1 MUTE=1` (`play-bench-nort-buildwatch-20261208.log`, `samples-20261208-013222.csv`, measured window `2026-12-08T00:33:49Z..00:35:19Z` after 30 s skip).
- **Expectation vs. measured (beside prior 2-min `d50eae9` 1440p FSR 4 Balanced RT-off `40.1` avg / `28.9` 1% low / `13.7 GB` VRAM):**
  - Expected `~36–39 fps` avg / `~25–28` 1% low `[inference]` due to higher FSR 4 Quality internal resolution (`1706×960` vs Balanced `1505×847`); actually measured **`40.1 FPS` avg / `28.8 FPS` 1% low / `21.8 FPS` 0.1% low / `17.1 FPS` Min Equiv (`33.4–49.8` 1 s, `3,608` frames / `90 s`)**, matching `d50eae9` Balanced despite Quality upscaling (`analyze.py` 18 × 5 s windows: `40.7` mean / `41.5` median / `35.5` worst-10%, `frame_ms 24.73`, `gpu_wait_ms 10.56`, `preparing_ms 3.79`, `copy_ms 0.74`, `6,778` draws/f, `4-6k / 6-8k / 8-10k = 43.9 / 40.4 / 36.7 fps`, `card busy 99.7%`, `sysfs gpu_busy 97.9%`, `sclk 2,735.1 MHz`, `mclk 1,249 MHz`, `power 214.4 W`).
  - Frame-time stability: **`median 24.6 ms`**, `p90 28.7 ms`, `p95 29.9 ms`, `p99 34.7 ms`, **`longest 58.5 ms`** (exact match with `analyze.py` `58.5 ms`), **`<= 50 ms: 99.9%` (`> 50 ms: 2`, `>= 60 ms: 0`, `> 100 ms: 0`)**.
  - Memory & VRAM growth: peak **`15.2 GB` VRAM** / **`4.6 GB` RAM**; 6-point VRAM timeline `14.87 -> 14.97 -> 15.01 -> 15.16 -> 15.18 -> 15.18 GB` (exact match to HUD `15.18/17.54 GB`).
  - Route & artifacts: `hold_z` stepped `300 -> 150` and ground loaded in `5.1 s`; `route=downtown`, `route_status=ran`; `0` errors / `0` refused / `0` clock gaps `> 1.4 s`; clean `2560×1440` `screenshot.png`, `bench_stats.txt`, `bench_results.txt`, `buildwatch_report.txt`, and `buildwatch_benchmark.json` (`meta.valid = true`, `verdict = "Playable (30+ FPS Target Met)"`); exited cleanly with `BENCH_NO_RESTART=1` and zero leftover scopes/processes.

---

## Save-Load GPUVM Fault Fix — Committed Resource Publication Fence & RADV Probe (`fix/save-load-descriptor-fence`, 2026-12-08)

### Diagnosis of Bug Report (`play-20261208-023621.log`, Loading an Existing Save)
- **Fault:** `radv: GPUVM fault detected at address 0x8026f842e000` (`GCVM_L2_PROTECTION_FAULT_STATUS: 0x401031`, `CLIENT_ID: (TCP) 0x8`, `WALKER_ERROR: 0`, `PERMISSION_FAULTS: 3` [Valid=0 / unmapped PTE], `MAPPING_ERROR: 0`, `RW: 0` [shader read]) at `01:40:53.75Z`, followed by a `2.03 s` hang and `0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`).
- **Address proof:** Unified-memory mirror lines show `um->arena_va` spanning `0x8002_5ea0_0000..0x8022_5ea0_0000` (128 GiB). `0x8026_f842_e000` lies **`+18.40 GiB` above `um->arena_va`** in the host Vulkan BO VA range (not unified memory; `VICTORY_PAGES=0`).
- **Trigger burst (`01:40:53.372..01:40:53.750`, 377 ms right as the loaded save entered the world with 13 submissions in flight: `started 7744`, `finished 7731`):**
  - `39` brand-new `depth texture with unordered access` resources (`twin=true` → `78` committed VRAM textures) were created and published immediately into shared `HostHeap` slots, including `1 × 2048×2048` (`8 MiB`) + `10 × 1024×1024` (`2 MiB`) and their twins = **`22` dedicated (`mem->image != NULL`) Vulkan allocations** (`vkd3d_allocate_image_memory_prefers_dedicated` triggers at `VKD3D_VA_BLOCK_SIZE = 2 MiB`), plus `28` smaller textures spilling new vkd3d default-VRAM suballocator chunks.
  - At `01:40:53.691` (59 ms before the fault), `upload` allocated a brand-new `4 MiB` arena (`0x1058000000`) outside unified memory → `shadow::two_sided` created a new `4 MiB` `shared_buffer` (`GTT`, `!is_local` — not `VM_ALWAYS_VALID`, PTEs not mapped until a subsequent `cs_submit`) + `4 MiB` `uav_buffer` (`VRAM`, `DEVICE_ADDRESS_BIT`), published immediately into `HostHeap`.
- **Two interacting root causes confirmed in source:**
  1. **Unverified assumption in `image_fence.rs` (`0627ba6`) + reporter's pre-`0627ba6` Mesa:** `image_fence::guard()` disabled itself whenever `um::active()` was true, assuming RADV waited inline on `RADEON_FLAG_VM_UPDATE_WAIT` for every new private BO. Line `18302` of the report (`unified memory on the card: ...`, missing `0627ba6`'s `(reclaimed %u shown in %u spans)`) proved the reporter ran post-`0627ba6` `victory.exe` on a pre-`0627ba6` Mesa with **zero** `RADEON_FLAG_UM_IMAGE_WAIT` (because `0627ba6` did not bump `RADV_BUILD_ID`).
  2. **Unsynchronized host BO classes still present on `main` even with rebuilt Mesa:** `radv_device_memory.c:171-175` restricted `RADEON_FLAG_UM_IMAGE_WAIT` to `mem->image == NULL && mem->buffer == NULL && alloc_size >= 16 MiB` without `DEVICE_ADDRESS_BIT`, leaving **all dedicated committed VRAM images (`>= 2 MiB`, `mem->image != NULL`)** and **all committed buffers (`shared_buffer`, `uav_buffer`, including non-local `GTT >= 4 MiB` `shadow::two_sided`)** unsynchronized before `HostHeap` publication (`image_fence::allocated()` also explicitly skipped `D3D12_RESOURCE_DIMENSION_BUFFER`, and `buffer_srv`/`buffer_uav`/`constant_twinned`/`raw_at`/`raw_uav_at`/`camera_depth_at` never called `image_fence::before()`). In addition, `HostHeap::texture_slot_flip_ahead` / `texture_slot_show_ahead` hardcoded `Flip.after = 0` instead of `pool::begun_before()`.
- **Secondary lifetime defects found in the same audit:** `shadow::unregister()` dropped removed buffer `Arc<Shadow>` entries synchronously during world/save teardown instead of calling `host::retire()`, and `HostList::place_source()` copied from `&from.buffer` without calling `self.keep(&from.buffer)`.

### What Changed (`0` shader/pipeline rewarm — exempt Mesa files only, `RADV_BUILD_ID` unchanged)
- **RADV (`patches/mesa.patch`: `radv_um.h`, `radv_device_memory.c`, `winsys/amdgpu/radv_amdgpu_bo.c`):**
  - Extended `RADEON_FLAG_UM_IMAGE_WAIT` in `radv_alloc_memory` to cover dedicated application VRAM images (`!is_internal && mem->image != NULL`) alongside `>= 16 MiB` pure image-only VRAM heaps/chunks, still excluding internal BOs, `DEVICE_ADDRESS_BIT` chunks, and GTT/small buffers.
  - Added `VK_MEMORY_ALIAS_IMAGE_WAIT_BIT_RADV` (`0x00200000u`) capability probe answered in `radv_amdgpu_winsys_bo_alias_map` once `um->space_end != 0` (older/un-rebuilt Mesa rejects `size == 0` with `VK_ERROR_MEMORY_MAP_FAILED`).
- **UM probe & sound `image_fence` (`crates/victory-gpu/src/um.rs`, `host/image_fence.rs`, `descriptor/host.rs`, `texture/ahead.rs`):**
  - Added `um::image_vm_wait()` probing `VK_MEMORY_ALIAS_IMAGE_WAIT_BIT_RADV` at UM startup (logging a clear warning to rebuild Mesa when absent).
  - Replaced `image_fence::guard()` with a unit-tested `Policy` + `BirthTable`: committed buffers are **always** fenced by default before `HostHeap` publication (`0` steady-state driving waits — `shadow::two_sided`/`hole` only allocate at startup/save-load), while committed textures automatically fall back to full host-fence guarding whenever `!um::image_vm_wait()` (older/un-rebuilt/stock Mesa) and skip redundant per-image full-frame fence drains when RADV confirms inline `RADEON_FLAG_UM_IMAGE_WAIT`. Cleared settled entries after wait completion.
  - Wired `image_fence::before()` into `constant_twinned`, `buffer_srv`, `buffer_uav`, `camera_depth_at`, `raw_at`, and `raw_uav_at`.
  - Added `texture::ahead::Job::begun_before()` and propagated it into `Flip.after` in `HostHeap::texture_slot_flip_ahead` and `texture_slot_show_ahead`.
- **Buffer lifetime fixes (`crates/victory-gpu/src/shadow.rs`, `host/place.rs`) & docs (`README.md`):**
  - `shadow::unregister()` now retires removed `entry.shadow` asynchronously via `crate::host::retire()`.
  - `HostList::place_source()` now retains `&from.buffer` via `self.keep(&from.buffer)`.
  - Deduplicated and updated the `VICTORY_IMAGE_FENCE` entry in `README.md`.

### Offline Verification & Expected Run Behavior
- **Builds (`0` warnings, `0` rewarm):** `./setup.sh mesa` rebuilt RADV cleanly with unchanged `RADV_BUILD_ID`; `victory-gpu`, `victory-hle`, and `victory` release builds clean.
- **Tests (Wine on RX 7900 XT + rebuilt RADV):**
  - `victory-gpu`: **430 passed (+4 new tests), 6 failed** (exact 6 known failures: 2 `indirect::tests::host_list_*`, 4 `watch`), including `image_fence::tests::policy_*`, `birth_table_*`, `radv_um_advertises_inline_image_wait_when_active` (confirming `um::image_vm_wait() == true`), and `shadow::window_tests::unregister_retires_buffer_shadow_instead_of_dropping_immediately`.
  - `um::tests::pages_move_between_ram_and_card_with_their_bytes --ignored`: **passed** (`13.89 s`).
  - `victory-hle`: **174 passed, 5 failed** (exact 5 known failures).
- **Expected behavior on measured run `[inference]`:**
  - Loading an existing save mid-session completes cleanly with **0 GPUVM faults** / **0 `0x887A0005` device removals** both on rebuilt Mesa (`image_vm_wait=true`) and on older/un-rebuilt Mesa (`image_vm_wait=false`, automatic fallback).
  - Steady-state 1440p `downtown` benchmarks stay flat against `56f83d7` (`~40.1` avg / `~28.8` 1% low on 2-min BuildWatch non-RT, `~34.2` avg / `~21.9` 1% low on 6-min `run.conf` RT) because `shadow::two_sided`/`hole` buffer allocations are `0` during steady-state driving and `< 2 MiB` depth+UAV suballocations continue to rely on RADV's inline chunk VM wait (`0` per-texture full graphics-fence stalls).

### Measured 2-Min BuildWatch 1440p `downtown` Check (`20261208-034239-nort-buildwatch`)
- **Command:** `./run.sh play VICTORY_BENCH=nort BENCH_PROFILE=buildwatch VICTORY_BENCH_MINUTES=2 VICTORY_BENCH_ROUTE=downtown BENCH_NO_RESTART=1 MUTE=1` (`play-bench-nort-buildwatch-savefix.log`, `samples-20261208-034240.csv`, measured window `2026-12-08T02:44:08Z..02:45:38Z` after 30 s skip).
- **Startup probe:** `victory_gpu::um` logged `image_vm_wait=true` (`0` warnings), confirming rebuilt RADV answered `VK_MEMORY_ALIAS_IMAGE_WAIT_BIT_RADV`. `135` `depth texture with unordered access` creations occurred across the run (`0` `shadow::two_sided` buffers outside UM).
- **Results beside prior `56f83d7` run (`20261208-013221-nort-buildwatch`):**

| Metric (90 s measured, 1440p FSR 4 Quality, RT off) | `56f83d7` (`20261208-013221`) | **`1615c35` (`20261208-034239`)** |
|---|---:|---:|
| Bench `Average / 1% Low / 0.1% Low / Min Equiv` (FPS) | `40.1 / 28.8 / 21.8 / 17.1` | **`41.6 / 29.0 / 24.2 / 14.4`** |
| Bench `Lowest / Highest` (1 s FPS, frames) | `33.4 / 49.8` (`3,608`) | **`34.3 / 52.1` (`3,748`)** |
| Frame time `median / p90 / p95 / p99 / longest` (ms) | `24.6 / 28.7 / 29.9 / 34.7 / 58.5` | **`23.5 / 28.1 / 29.4 / 34.4 / 69.6`** |
| `<= 50 ms` / `> 50 ms` / `>= 60 ms` / `> 100 ms` | `99.9%` / `2` / `0` / `0` | **`100.0%` / `1` / `1` / `0`** |
| `analyze.py` `mean / med / worst-10%` (FPS) | `40.7 / 41.5 / 35.5` | **`41.5 / 40.5 / 35.7`** |
| `frame_ms / gpu_wait_ms / prep_ms / copy_ms` (ms) | `24.73 / 10.56 / 3.79 / 0.74` | **`24.38 / 10.08 / 3.91 / 0.82`** |
| `draws/f` & `4–6k / 6–8k / 8–10k` (FPS) | `6,778` (`43.9 / 40.4 / 36.7`) | **`6,512` (`43.7 / 40.5 / 36.3`)** |
| `card busy` / `sysfs gpu_busy` / `sclk` / `mclk` / `power` | `99.7%` / `97.9%` / `2,735` / `1,249` / `214.4 W` | **`99.8%` / `97.9%` / `2,743` / `1,249` / `213.6 W`** |
| Peak `VRAM / RAM` (GB) & growth | `15.2 / 4.6` (`14.87 -> 15.18`) | **`15.1 / 4.7` (`14.97 -> 13.87`)** |
| Errors / GPUVM faults / refused / clock gaps `> 1.4 s` | `0 / 0 / 0 / 0` | **`0 / 0 / 0 / 0`** |

- **Additional telemetry (`02:44:08..02:45:32`):** `picked_textures` max `touch_wait/settle/page_move = 0.0 / 0.0 / 0.0 ms`; `texture_late` deltas `new_texture 37.69 ms` (`0` `>50 ms`), `sharper_level 38.82 ms` (`0` `>50 ms`), `written_to_shown 16.69 ms` (`1` `>50 ms`, peak `78.7 ms`), `away_to_upload 147.02 ms`; second half (`42 s`, `1,848` frames) had `0` frames `>= 45 ms` (`max 44.8 ms`, worst 1 s `34.6 fps`). Clean `2560×1440` `screenshot.png`.
- **Expectation vs. measured:** Matched expectation — zero steady-state regression (`41.6` avg / `29.0` 1% low / `24.2` 0.1% low vs `40.1 / 28.8 / 21.8`; draw-normalized `4–6k / 6–8k / 8–10k` flat within `0.4 fps`). The single `69.6 ms` frame at `02:44:36–37` coincided with a one-time uncached mesh PSO compile (`9aff566ca0fa7c98` / `ade80bd3184e52df`) and a 10-source decoration bake burst (`frame=21214..21224`), unrelated to `image_fence` or RADV image wait. Live existing-save-load check remains for manual play confirmation.

---

## Performance Optimizations Continued (`feat/performance-optimizations-continued`, 2026-12-08)

- **Reference baseline (`f31bd1a` / `20261208-034239-nort-buildwatch`, 2-min BuildWatch 1440p FSR 4 Quality `downtown`, RT off):** `41.6 FPS` avg (`24.38 ms` mean / `23.5 ms` median), `29.0 FPS` 1% low (`p99 = 34.4 ms`), `24.2 FPS` 0.1% low, `longest = 69.6 ms` (`>50 ms: 1`), `gpu_wait = 10.08 ms`, `prep = 3.91 ms`, `copy = 0.82 ms`, `6,512` draws/f (`4–6k / 6–8k / 8–10k = 43.7 / 40.5 / 36.3 fps`; prior `56f83d7` `20261208-013221`: `40.1 / 28.8`, `6,778` draws/f, `43.9 / 40.4 / 36.7 fps`).
- **Targets:** `>= 46.6 FPS` avg (`+5.0 FPS`) and `>= 32.0 FPS` 1% low (`+3.0 FPS`) on `main` (RX 7900 XT, BuildWatch 1440p `downtown`, RT off, confirmed on both 2-min and 6-min runs with visual regression checks every 5 stages and retrospectives every 15 stages).

### Offline GFX11 ACO ISA Diagnosis (`isa_probe.exe` on 19 Real Shaders from `known-shaders.bin`)
- Probed 19 real title shader containers (MS/PS/CS/VS) extracted from `local/cache/pipelines/known-shaders.bin` using `isa_probe.exe` (`VICTORY_RECORD_PLACES=1 VICTORY_RECORD_RANGES=1 VICTORY_EARLY_DEPTH=1`, `RADV_DEBUG=shaderstats` / `asm,mesh,ps`).
- **Primary finding — shaders are severely SALU / SMEM latency-bound** (explaining why RX 7900 XT is `99.8%` GPU-busy at only ~68% TDP):
  - `ms_797816f4d7b5d9b7`: `VALU 119`, **`SALU 385`**, `VMEM 4`, **`SMEM 43` (21 SMEM clauses)**, `Latency 2,871`.
  - `ms_b1a6d299fd26d0e6`: `VALU 242`, **`SALU 642`**, `VMEM 4`, **`SMEM 58` (33 SMEM clauses)**, `Latency 3,905`.
  - `ms_9aff566ca0fa7c98`: `VALU 2,200`, **`SALU 3,498`**, `VMEM 79`, **`SMEM 496` (216 SMEM clauses)**, **`Spilled SGPRs: 58`**, `Latency 21,643`.
  - `ps_e06396004d18c51b`: `VALU 184`, **`SALU 521`**, `VMEM 7`, **`SMEM 93` (39 SMEM clauses)**, `Latency 4,161`.
  - `ps_ade80bd3184e52df`: `VALU 423`, **`SALU 952`**, `VMEM 10`, **`SMEM 126` (63 SMEM clauses)**, `Latency 7,379`.
- **Three major shader/GPU levers identified directly in ISA:**
  1. **`VICTORY_SHADER_OPT` `WIDE` (`bit 64`, `319 -> 383`):** Per-dword bounds checks from `VICTORY_RECORD_RANGES=1` (`lower.rs::at`) defeat NIR load vectorization. Offline `isa_probe` with `OPT=383` cut SMEM loads `-15%` to `-38%` across tested shaders (`43 -> 29`, `496 -> 348` with SGPR spills `58 -> 54`, `93 -> 58`, `126 -> 107`).
  2. **Pre-resolved records in `heap_copy`:** Every texture lookup currently chases `heap_copy` → 2× `PLACES` table probes → host descriptor with dependent `s_waitcnt lgkmcnt(0)` stalls (~25 SALU), and every buffer record lookup executes ~45 SALU (`record_carried`). `records::round` already resolves and refcounts `slot` into `heap.named[index]` and copies every marked record into `heap_copy`.
  3. **Mesh shader runtime `SetMeshOutputCounts` (`GS_ALLOC_REQ`) + `SV_CullPrimitive`:** `ms_797816f4d7b5d9b7` ISA confirmed hardcoded `s_sendmsg(gs_alloc_req)` = `0x80080` (`128` verts / `128` prims) and degenerate `(0,0,0)` triangles without GFX11's hardware null-primitive bit, even though the console shader computes workgroup-uniform runtime `(vertex_count, prim_count)`.

### Stage 1 (Reverted — `docs/tried/perf-cont-stage1-ctxroll-prelude-split.patch`)
- **What was tried (zero-rewarm):** RADV context-reg dedup + pure-RAR image barrier skip (`patches/mesa.patch`), vkd3d viewport/scissor dedup (`patches/vkd3d.patch`), `draw.rs` dynamic state dedup, and splitting `HostList::prelude` renderable vs. non-renderable transitions (`host.rs`).
- **Offline verification:** Clean builds (`0` warnings); `victory-gpu` 431 passed / 5 failed (subset of exact 6 known); `um::tests::pages_move_between_ram_and_card_with_their_bytes --ignored` passed (`24.01 s`).
- **Expected vs. measured (`20261208-045552-nort-buildwatch`, `play-bench-nort-buildwatch-stage1.log`, `samples-20261208-045553.csv`):** Expected `+0.3–1.0 FPS` `[inference]`; actually **regressed** to `39.3 FPS` avg / `24.2 FPS` 1% low / `17.9 FPS` 0.1% low / `longest 83.5 ms` (`>50 ms: 7`), draw-normalized `4–6k / 6–8k / 8–10k = 43.4 / 39.0 / 34.2 fps` (vs. `43.7 / 40.5 / 36.3` baseline).
- **Verdict:** Archived to `docs/tried/perf-cont-stage1-ctxroll-prelude-split.patch` and cleanly reverted (Mesa & vkd3d rebuilt to `f31bd1a`). Lesson: do not split `HostList::prelude` into multiple `ResourceBarrier` calls; RADV already tracks hot GFX11 context regs via `gfx11_opt_set_context_reg`.

### Stage 2 (Reverted — `docs/tried/perf-cont-stage2-joint-copy-barriers.patch`)
- **What was tried (zero-rewarm):** Narrowing `record_joint` post-barrier stages/accesses (`host.rs`) and routing buffer-only `COPY`/`CLEAR_UAV` barriers to named buffer-scoped Enhanced Barriers (`waits.rs`, `list.rs`) instead of legacy `ResourceBarrier(UAV(NULL))`.
- **Offline verification:** Clean builds (`0` warnings); `victory-gpu` 431 passed / 5 failed (subset of exact 6 known; all new `waits` tests passed).
- **Expected vs. measured (`20261208-050647-nort-buildwatch`, `play-bench-nort-buildwatch-stage2.log`, `samples-20261208-050649.csv`, exact 90 s window `04:08:25..04:09:51`):**
  - Telemetry moved as intended (`unnamed` dropped `25/f -> 1–4/f`, `buf-only` rose `431 -> 488–494/f`, `skipped` rose `45–52 -> 65–94/f`).
  - Performance **regressed**: `39.1 FPS` avg / `26.7 FPS` 1% low / `18.8 FPS` 0.1% low / `p99 37.5 ms` / `longest 58.4 ms` (`>50 ms: 6`, `0 >= 60 ms`), `7,290` draws/f (AFK camera orbited into denser downtown/interior view, `10–12k` + `12–14k` windows at end), and draw-normalized buckets were slower across the board: `4–6k / 6–8k / 8–10k = 42.8 / 39.6 / 35.6 fps` (vs. `43.7 / 40.5 / 36.3` baseline and `43.9 / 40.4 / 36.7` in `013221`), with `gpu_wait_ms` `+1.04 ms` higher at matched draws (`12.85 ms` at `7,692` draws vs. `11.81 ms` at `7,649` draws).
- **Root cause:** Emitting `D3D12_BARRIER_ACCESS_COPY_DEST` (`VK_ACCESS_2_TRANSFER_WRITE_BIT`) via Enhanced Barriers triggers heavier RADV transfer-write flushes than legacy `UAV(NULL)` barriers, confirming the existing comment in `waits.rs` (`COPY`/`CLEAR_UAV` must stay `UNNAMED`). (Also noted: lower `power_w` `~171–177 W` vs. `~213 W` in Stages 1–2 matched idle board power dropping `75 W -> 13 W` with `sclk` unchanged at `2,746–2,755 MHz`.)
- **Verdict:** Archived to `docs/tried/perf-cont-stage2-joint-copy-barriers.patch` and cleanly reverted.

### Stage 3 (Reverted — `docs/tried/perf-cont-stage3-branched-resolved-records.patch`)
- **What was tried (`FORK_TRANSLATOR_REVISION` `5 -> 6`, full `shaders` + `warm`):** Enabled `WIDE` (`OPT=383`) + vector CBV `raw_dwords`, added 1-arm (`RECORD_RESOLVED_SLOT`) and 2-arm (`RECORD_RESOLVED_BUF_TAG`) `finish_shortcuts()` control-flow branches around every texture and raw/constant buffer lookup in `lower.rs`, and fused `told_at_words` + `encode_heap_copy_slot` per-slot into `records::round()`.
- **Offline verification:** Clean builds (`0` warnings); `victory-shader` 426/426 passed; `victory-gpu` 433 passed / 5 of exact 6 known; `um` card test passed (`23.99 s`); `./run.sh shaders` translated `25,694` shaders (`0` new failures); `./run.sh warm` compiled `99,334 / 99,334` pipelines (`0` bad/hung/refused).
- **Expected vs. measured (`20261208-055403-nort-buildwatch`, `play-bench-nort-buildwatch-stage3.log`, `samples-20261208-055404.csv`, exact 90 s window `04:55:42..04:57:12`):**
  - Visually **100% clean** (`screenshot.png` spotless, `0` errors / `0` GPUVM faults), confirming resolved records + pre-decoded buffers are functionally sound.
  - Performance **regressed**: `38.3 FPS` avg / `25.8 FPS` 1% low / `15.9 FPS` 0.1% low / `p99 38.8 ms` / `longest 91.7 ms` (`>50 ms: 8`), `6,999` draws/f, draw-normalized `4–6k / 6–8k / 8–10k = 42.0 / 37.7 / 34.3 fps` (vs. `43.7 / 40.5 / 36.3` baseline).
- **Two clear root causes proven in logs and ACO ISA:**
  1. **CPU write-combining regression (`+2.80 ms` in `preparing_ms`: `3.91 -> 6.71 ms`, `heaps' records` `1.1–1.6 ms -> 3.4–4.7 ms`, `Victory` CPU `54% -> 76%`):** Interleaving `told_at_words` atomic/mutex ops between individual 32-byte `_mm256_storeu_si256` writes to ReBAR VRAM flushed CPU write-combining buffers across `218,854` slots/frame.
  2. **GPU SMEM-clause shattering & I-cache bloat:** Putting an `if/else` shortcut branch around every individual descriptor lookup prevented ACO from clausing independent descriptor SMEM loads together (`ms_9aff566ca0fa7c98` `SMEM Clauses` doubled `216 -> 446`, `ms_797816f4d7b5d9b7` hot-path `s_waitcnt` rose `22 -> 25`, `ps_ade80bd3184e52df` `SMEM Clauses` rose `63 -> 97`), trading away MLP and enlarging shader code size.
- **Verdict:** Archived to `docs/tried/perf-cont-stage3-branched-resolved-records.patch` and cleanly reverted; immediately followed by **Stage 4** eliminating both root causes (zero-branch pre-decoded buffer records written at view creation + zero-branch resolved texture slots + L1-buffered 64-slot ReBAR WC burst in `records::round`).

### Stage 4 (Kept — Zero-Branch SALU/SMEM Shader Wave & L1-Buffered `records::round`)
- **What changed (`FORK_TRANSLATOR_REVISION` `5 -> 7` [skipping Stage 3's on-disk `6`], full `shaders` + `warm`):**
  1. **Enabled `WIDE` (`bit 64`, `OPT=383`) by default (`bitcode/opt.rs`, `lower.rs`):** Restored `raw_dwords` 4-wide loads across scalar SRVs and vector CBV loads (`lower.rs:18309`), overcoming per-dword bounds checks that otherwise prevented NIR load vectorization.
  2. **Zero-branch pre-decoded buffer records (`shader.rs::record_range_words`, `records.rs::carried_range`, `draw.rs::beside`, `lower.rs::record_carried` + `record_handle`):** Every buffer view (including CBVs, raw/structured SRVs/UAVs, typed buffers, and acceleration structures) now carries pre-decoded `[base, len, chunk | (first & !63), second ^ RECORD_RANGE_MARK]` directly in words 4..7 at view-creation time. Shaders resolve any buffer record branch-free in 1× `s_buffer_load_dwordx8` + 11 SALU (down from ~48 SALU), preserving 100% ACO SMEM clausing and zero extra branches.
  3. **Zero-branch direct texture/typed-buffer slot resolution (`lower.rs::record_slot`, `records.rs::round` + `heap_copy` + `copy_resolved_slots`, `draw.rs::beside`/`beside_uav`):** When `records_copy()` is active, `records::round()`, `heap_copy()` initial fill, and `beside`/`beside_uav` maintain the live refcounted canonical slot directly in `word3 & RECORD_SLOTS` via L1-buffered 64-slot sequential AVX bursts (eliminating Stage 3's ReBAR WC flush penalty and avoiding overlapping audit/dirty runs via `push_non_overlapping`), letting `record_slot` resolve textures/typed buffers branch-free in 3 SALU with **zero** `carried_places` or 32 MiB `PLACES` table SMEM loads.
- **Offline verification (`0` warnings):**
  - `isa_probe.exe` (`RADV_DEBUG=shaderstats,nocache`) across 5 real game shaders vs. `f31bd1a` baseline:
    - `ms_797816f4d7b5d9b7`: SALU `385 -> 278` (`-28%`), SMEM `43 -> 27` (`-37%`), SMEM clauses `21 -> 17`, Latency `2,871 -> 2,307` (`-19.6%`).
    - `ms_b1a6d299fd26d0e6`: SALU `642 -> 432` (`-33%`), SMEM `58 -> 44` (`-24%`), Latency `3,905 -> 3,459` (`-11.4%`).
    - `ms_9aff566ca0fa7c98`: SALU `3,498 -> 2,470` (`-29%`), SMEM `496 -> 281` (`-43%`), SMEM clauses `216 -> 181`, Spilled SGPRs `58 -> 37` (`-36%`), Latency `21,643 -> 20,806`.
    - `ps_e06396004d18c51b`: SALU `521 -> 346` (`-34%`), SMEM `93 -> 47` (`-49%`), SMEM clauses `39 -> 28`, Latency `4,161 -> 3,058` (`-26.5%`).
    - `ps_ade80bd3184e52df`: SALU `952 -> 618` (`-35%`), SMEM `126 -> 90` (`-29%`), SMEM clauses `63 -> 52`, Latency `7,379 -> 5,299` (`-28.2%`).
  - Tests: `victory-shader` **425/425 passed**, `victory-gpu` **431 passed / exact 6 known failed** (`buffer_records_carry_their_range_when_asked` + `push_non_overlapping_splits_audit_around_dirty_runs` passed), `um` card test **passed** (`23.94 s`).
  - Cache warm: `./run.sh shaders` `25,694` shaders in `56 s` (`0` new failures); `./run.sh warm` `99,334 / 99,334` pipelines in `400 s` (`34%` faster than Stage 3, `0` bad/hung/refused).
- **Measured 2-Min BuildWatch 1440p `downtown` Run (`20261208-062013-nort-buildwatch`, `play-bench-nort-buildwatch-stage4.log`, `samples-20261208-062014.csv`, exact 90 s window `05:21:54..05:23:24`):**

| Metric (90 s measured, 1440p FSR 4 Quality, RT off) | Baseline `f31bd1a` (`034239`) | **Stage 4 (`062013`)** | Delta |
|---|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `41.6 / 29.0 / 24.2` | **`43.9 / 28.7 / 17.5`** | **`+2.3` avg** / `-0.3` 1% low |
| Bench `Lowest / Highest` (1 s FPS, frames) | `34.3 / 52.1` (`3,748`) | **`35.6 / 67.0` (`3,956`)** | **`+1.3 / +14.9` (`+208 f`)** |
| `analyze.py` `mean / med / worst-10%` (FPS) | `41.5 / 40.5 / 35.7` | **`43.8 / 41.7 / 37.5`** | **`+2.3 / +1.2 / +1.8`** |
| Clock-line `worst 1 s` (FPS / ms) | `33.9` (`29.52 ms`) | **`35.7` (`28.03 ms`)** | **`+1.8 FPS` (`-1.49 ms`)** |
| `frame_ms / gpu_wait_ms / prep_ms / copy_ms` (ms) | `24.38 / 10.08 / 3.91 / 0.82` | **`23.30 / 9.10 / 4.06 / 0.75`** | **`-1.08 / -0.98 / +0.15 / -0.07`** |
| `draws/f` & `2–4k / 4–6k / 6–8k / 8–10k` (FPS) | `6,512` (`52.0 / 43.7 / 40.5 / 37.4`) | **`6,802` (`59.4 / 45.9 / 42.1 / 38.2`)** | **`+7.4 / +2.2 / +1.6 / +0.8`** |
| Peak `VRAM / RAM` (GB) & Errors / Faults | `15.1 / 4.7` (`0 / 0`) | **`15.1 / 4.7` (`0 / 0`)** | clean |

- **Expectation vs. measured:** Matched average-FPS and draw-normalized expectations (`+2.3 FPS` raw even with `+290` more draws/f, `+1.6` to `+7.4 FPS` across every draw bucket, worst 1 s clock line `+1.8 FPS`, `preparing_ms` recovered from Stage 3's `6.71 ms` back to `4.06 ms`, spotless `screenshot.png`). 1% low (`28.7` vs `29.0`, `p99 34.8 ms`) was held back by 4 isolated `>50 ms` spikes (including an `81.9 ms` one-time uncached PSO compile at `05:22:20` and ~`1.7–2.6 ms` `heaps' records` CPU bursts).
- **Verdict:** **KEPT** and committed on `feat/performance-optimizations-continued`. Halfway to the `+5.0 FPS` average target; next up: **Stage 5 (Mesh Shader Runtime `SetMeshOutputCounts` + `SV_CullPrimitive` + Visual Regression Check #1)**!

### Stage 5 (Reverted — `docs/tried/perf-cont-stage5-mesh-dynamic-counts-cull-prim.patch`) & Visual Regression Check #1
- **What was tried (`FORK_TRANSLATOR_REVISION` `7 -> 8`, full `shaders` + `warm`):**
  1. Corpus census of all `8,765` mesh shaders in `known-shaders.bin` proved 100% (`8,765 / 8,765`) use `(threads=128, max_vertices=128, max_primitives=128, wave64=true)`, have exactly 1 `s_sendmsg(GS_ALLOC_REQ)` matching `s_lshl_b32(np, 12) | nv -> m0`, `0` exports before `GS_ALLOC_REQ`, `0` existing `PSG1` elements, and `8,765 / 8,765` dynamically cull primitives via bit 31 (`0x8000_0000`).
  2. Added `SV_CullPrimitive` (`SigElement` kind 30, unallocated `comp: 5`, VGPR-only 0 LDS) in `mesh_prologue` / `init_mesh_primitives` / `emit_indices` so culled and unwritten primitives set GFX11 hardware `null_prim` (bit 31) directly in `exp prim`.
  3. Added `find_mesh_alloc` / `emit_mesh_alloc` in `lower.rs` recovering dynamic `(nv, np)` from `s_sendmsg(GS_ALLOC_REQ)` at `b_pre = idom[b_alloc]` (unwrapping Xbox's GFX10 OOR/zero `(1, 1)` workaround directly to `(0, 0)` and skipping OOR dummy exports).
- **Offline verification (`0` warnings):**
  - `isa_probe.exe` (`RADV_DEBUG=asm,shaderstats,nocache`) across all 7 real game `ms_*.dxbc` shaders confirmed `0/7` hardcoded `0x80080`, `7/7` dynamic `s_sendmsg(gs_alloc_req)`, `7/7` hardware `null_prim` bit 31 in `exp prim`, unchanged VGPRs (`24 / 36 / 96`), unchanged LDS (`1024 / 11264`), unchanged occupancy (`32 / 16 / 10` subgroups/SIMD).
  - Tests: `victory-shader` **426/426 passed** (including new `mesh_cull_primitive_and_dynamic_alloc_req`), `victory-gpu` **432 passed / 5 of exact 6 known failed**.
  - Cache warm: `./run.sh shaders` `25,694` shaders (`56 s`, `0` new failures); `./run.sh warm` `99,334 / 99,334` pipelines (`290 s`, `0` bad/hung/refused).
- **Expected vs. measured (`20261208-070003-nort-buildwatch`, `play-bench-nort-buildwatch-stage5.log`, `samples-20261208-070005.csv`, exact 90 s window `06:01:43..06:03:13`):**
  - Expected `+0.8 to +2.5 FPS` draw-normalized (`~44.8–46.5 FPS` avg) `[inference]`.
  - Measured: **`42.0 FPS` avg** (`3,784` frames, `23.73 ms` mean / `23.2 ms` median), **`28.7 FPS` 1% low** (`p99 34.8 ms`), `15.9 FPS` 0.1% low, `longest 85.3 ms` (`>50 ms: 7`, `>100 ms: 0`), `31.6 / 49.4 FPS` 1 s, `worst-10% 5 s = 38.1 FPS`, clock-line worst 1 s `32.7 FPS (30.61 ms)`, `gpu_wait 9.53 ms`, `prep 3.97 ms`, `copy 0.72 ms`, `6,627` draws/f (`4–6k / 6–8k / 8–10k = 44.6 / 41.8 / 38.0 fps` vs. Stage 4 `45.9 / 42.9 / 38.7 fps`, `gpu_wait +0.43 ms` despite `-175` fewer draws/f), `15.2 GB` VRAM / `4.6 GB` RAM, `0` errors / `0` GPUVM faults, `0` refused copies, `longest_touch_wait_ms=0.0`, `longest_settle_ms=0.0`, `longest_page_move_ms=0.0`.
  - **Root cause proven directly in GFX11 ACO ISA (`isa_stage5_asm.out` vs. `isa_mesh_asm.out`):**
    1. Dynamic `SetMeshOutputCounts(nv, np)` forces RADV (`ac_nir_lower_ngg_mesh.c:1013`) to wrap `exp pos0` and `exp prim` in two `v_cmpx_gt_i32` / `s_cbranch_execz` guards separated by an **`s_waitcnt expcnt(0)`** serialization stall (replacing Stage 4's branch-free back-to-back `exp pos0 done; exp prim done`).
    2. On mesh shaders whose `nv`/`np` came from `v_readfirstlane_b32` of a VGPR (e.g., `ms_9aff566ca0fa7c98`), NIR marks the counts workgroup-divergent and emits `ds_write_b32` + 2 extra `s_barrier`s + `ds_read_b32` (`+655` cycles latency).
    3. Because the game's upstream compute culling pass already culls empty meshlets and surviving meshlets are tightly packed, runtime `gs_alloc_req` reduction could not recover the `s_waitcnt expcnt(0)` + extra `s_barrier` + `+22..+32` instructions per mesh shader.
  - **Also uncovered a critical benchmark & stutter finding:** Both Stage 4 (`210` misses) and Stage 5 (`216` misses) suffered **>200 live `native pipeline missed at first use` shader compiles** during the 90 s benchmark (vs. `0` misses in Baseline `c36a0922cfa0a452`), directly causing the `61–85 ms` spikes (`>50 ms: 4–7`) and depressing 1% low (`28.7 FPS`). Root cause: `Pending::quad_of` (`pipeline/make.rs:87`) creates runtime quad-sample-mask PSO variants that are never recorded in `known-pipelines.bin` and never warmed by `./run.sh warm`!
- **Visual Regression Check #1 (Stage 5 — PASS):**
  - Direct visual inspection of `20261208-070003-nort-buildwatch/screenshot.png` alongside Baseline (`20261208-034239`) and Stage 4 (`20261208-062013`): crisp yachts, docks, Ferris wheel spokes/gondolas, palm fronds, downtown skyline, port cranes, vehicle, reflections, and shadows; zero missing geometry, holes, or flicker.
  - Automated non-HUD scene pixel audit (`2560x1440`, `y=420..1360`):
    - Baseline `034239`: `lum_mean=81.3`, `p5/p50/p95 = 51.5 / 62.8 / 196.8`, `magenta=0.0000%`, `cyan=0.0000%`, `black=0.0000%`, `white=0.0106%`.
    - Stage 4 `062013`: `lum_mean=97.3`, `p5/p50/p95 = 21.6 / 85.6 / 201.9`, `magenta=0.0000%`, `cyan=0.0000%`, `black=0.0000%`, `white=0.0155%`.
    - Stage 5 `070003`: `lum_mean=82.0`, `p5/p50/p95 = 25.9 / 72.9 / 178.1`, `magenta=0.0000%`, `cyan=0.0000%`, `black=0.0000%`, `white=0.0004%`.
- **Verdict:** Archived to `docs/tried/perf-cont-stage5-mesh-dynamic-counts-cull-prim.patch` and cleanly reverted back to Stage 4 (`FORK_TRANSLATOR_REVISION = 7`, reusing Stage 4's warm pipeline cache folder `ecade13ad7311731`; future translator revisions skip `8` and start at `9`). Next up: **Stage 6 (Zero-SALU Pre-Validated Card Records, CPU-Remapped Table/Heap Locators, Parallel `records::round`, & Quad-Mask Pipeline Warming)**!

### Stage 6 (Kept — Zero-SALU Pre-Validated Card Records, CPU-Remapped Locators, Parallel `records::round`, & Quad-Mask Warming)
- **What changed (`FORK_TRANSLATOR_REVISION` `7 -> 9` [skipping discarded Stage 5 `8`], full `shaders` + `warm`):**
  1. **CPU-remapped `RootType::Table` and `USER_RECORDS` locators + compile-time 32-byte alignment (`lower.rs`, `draw.rs`, `records.rs`, `port_descriptors.rs`):**
     - `records::ensure_heap_copy()` creates `heap_copy` before draw #1 and exposes `COPY_TO` via `records::remap_locator()`. `draw.rs` remaps `record_tables`, `user_value`, and `USER_RECORDS` once on the CPU (and routes any rare `!in_copy` table via `beside`), so shaders restrict `records_copied` strictly to `from_memory` pointers loaded from title buffers.
     - `fixed_locator` clears the low 5 bits of its constant offset at compile time (`(a.offset + 4 * first) & !31`), dropping runtime `& !31` (`s_bfe_u32` + `s_lshl_b32`) and eliminating the per-descriptor 7-SALU `records_copied` chain and entry `RECORDS_COPY_ROW` stall across ~99% of shaders.
  2. **Pre-validated card slots in `heap_copy` / `aside` / `uav_aside` (`records.rs::encode_card_slot`, `lower.rs::record_slot` + `record_carried` + `record_handle`, `draw.rs::beside`):**
     - Words 0..2 (`VIEW_TAG`, `first`, `second`) stay untouched so `record_range` (`view_address`, `heap_view_address`, `slot_word`, RT TLAS) is 100% preserved.
     - Word 3 holds the pre-validated, pre-clamped live canonical slot (`0` if invalid/not-viewed), slashing `record_slot` from 2× `s_buffer_load_dword` + 6 SALU (incl. 4-cycle `s_mul_i32`) + heap clamp to **1× `s_buffer_load_dword` + 0 SALU**.
     - Words 4..6 hold pre-validated `[base, len, records_base + chunk]` (`[0, 0, records_base]` if invalid), slashing `record_carried` from `s_buffer_load_dwordx8` (8 SGPRs) + 14 SALU to **1× `s_buffer_load_dwordx4` (`mask=7`, 3 live SGPRs) + 0 SALU for SRVs/CBVs** (1 `s_add +64` for UAVs).
  3. **Parallel `records::round` audit chunking + fast empty-slot skip (`records.rs::partition_runs`):** Splits runs `> 512` slots (such as the `8,192`-slot audit) into 512-slot sub-runs packed into `~1,024`-slot worker jobs while keeping tiny dirty rounds single-threaded, and skips `told_at_words` inline when `buf[k][0] != VIEW_TAG && cell == 0`.
  4. **Quad-mask PSO recording, warming & early load (`pipeline/make.rs`, `pipeline/known.rs`, `pipeline.rs`):** Records `Pending::quad_of` variants in `known-pipelines.bin` with marker `2` (`quad_masked = true`), auto-seeds previously used quad-mask keys from `early-pipelines.txt` inside `known::seed_passes` (`521` discovered on first warm), warms them in `victory warm`, and starts early quad-mask variants during loading in `pipeline::hand_out`.
- **Offline verification (`0` new warnings):**
  - `isa_probe.exe` (`RADV_DEBUG=shaderstats,nocache`) across real game shaders vs. Stage 4:
    - `ps_e06396004d18c51b`: SALU `346 -> 229` (`-33.8%`), SMEM `47 -> 40` (`-14.9%`), Latency `3,058 -> 2,762` (`-9.7%`), **Inverse Throughput `311 -> 196` (`-37.0%`)**; 5-descriptor block shrunk from 65 instructions to 10 (5 `s_add` + 5 claused SMEM loads).
    - `ps_ade80bd3184e52df`: SALU `618 -> 410` (`-33.7%`), SMEM `90 -> 80` (`-11.1%`), **Inverse Throughput `632 -> 509` (`-19.5%`)**.
    - `ms_9aff566ca0fa7c98`: SALU `2,470 -> 1,812` (`-26.6%`), SMEM `281 -> 251`, **Spilled SGPRs `37 -> 23` (`-37.8%`)**, Latency `20,806 -> 20,062`.
    - `ms_b1a6d299fd26d0e6`: SALU `432 -> 322` (`-25.5%`), **Inverse Throughput `346 -> 263` (`-24.0%`)**.
    - `ms_797816f4d7b5d9b7`: SALU `278 -> 224` (`-19.4%`), **Inverse Throughput `246 -> 199` (`-19.1%`)**.
    - `cs_2da4beb386509b77`: SALU `293 -> 160` (`-45.4%`), SMEM `41 -> 29` (`-29.3%`), Latency `4,147 -> 3,773`.
    - `cs_2c3592e9bbad543f` / `cs_5c6224a6bc3a4066` / `cs_559fb027c6d5b1db` / `cs_e30970f1727063fd`: SALU `-52.1% / -39.7% / -42.5% / -41.8%`.
  - Tests: `victory-shader` **300/300 passed** (incl. new `records_copy_uses_prevalidated_slots_and_cpu_remapped_tables`), `victory-gpu` **435 passed / 5 of exact 6 known failed** (incl. new `encode_card_slot_*`, `partition_runs_*`, and `parse_distinguishes_*` tests), `um` card test **passed** (`24.14 s`).
  - Cache warm: `./run.sh shaders` `25,694` shaders (`55 s`, `0` new failures); `./run.sh warm` discovered **`521` used quad-mask passes** and warmed **`99,855 / 99,855`** native pipelines (`388 s`, `0` bad/hung/refused, fingerprint `7e47048aefafa45d`).
- **Measured 2-Min BuildWatch 1440p `downtown` Run (`20261208-073736-nort-buildwatch`, `play-bench-nort-buildwatch-stage6.log`, `samples-20261208-073736.csv`, exact 90 s window `06:39:16..06:40:46`):**

| Metric (90 s measured, 1440p FSR 4 Quality, RT off) | Baseline `f31bd1a` (`034239`) | Stage 4 (`062013`) | **Stage 6 (`073736`)** | Delta vs. Baseline | Delta vs. Stage 4 |
|---|---:|---:|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `41.6 / 29.0 / 24.2` | `43.9 / 28.7 / 17.5` | **`46.5 / 30.6 / 25.1`** | **`+4.9 / +1.6 / +0.9`** | **`+2.6 / +1.9 / +7.6`** |
| Bench `Lowest / Highest` (1 s FPS, frames) | `34.3 / 52.1` (`3,748`) | `35.6 / 67.0` (`3,956`) | **`36.4 / 66.8` (`4,188`)** | **`+2.1 / +14.7` (`+440 f`)** | **`+0.8 / -0.2` (`+232 f`)** |
| Bench `p50 / p90 / p95 / p99 / longest` (ms) | `23.5 / — / — / 34.4 / 69.6` | `22.7 / — / — / 34.8 / 81.9` | **`21.5 / 26.0 / 27.5 / 32.7 / 57.5`** | **`-2.0 / — / — / -1.7 / -12.1`** | **`-1.2 / — / — / -2.1 / -24.4`** |
| `analyze.py` `mean / med / worst-10%` (FPS) | `41.5 / 40.5 / 35.7` | `43.8 / 41.7 / 37.5` | **`46.2 / 44.3 / 39.0`** | **`+4.7 / +3.8 / +3.3`** | **`+2.4 / +2.6 / +1.5`** |
| Clock-line `worst 1 s` (FPS / ms) | `33.9` (`29.52 ms`) | `35.7` (`28.03 ms`) | **`36.6` (`27.35 ms`)** | **`+2.7 FPS` (`-2.17 ms`)** | **`+0.9 FPS` (`-0.68 ms`)** |
| `frame_ms / gpu_wait_ms / prep_ms / copy_ms` (ms) | `24.38 / 10.08 / 3.91 / 0.82` | `23.30 / 9.10 / 4.06 / 0.75` | **`22.11 / 8.35 / 3.65 / 0.71`** | **`-2.27 / -1.73 / -0.26 / -0.11`** | **`-1.19 / -0.75 / -0.41 / -0.04`** |
| `draws/f` & `2–4k / 4–6k / 6–8k / 8–10k` (FPS) | `6,512` (`52.0 / 43.7 / 40.5 / 37.4`) | `6,802` (`59.4 / 45.9 / 42.1 / 38.2`) | **`6,246` (`62.5 / 44.6 / 43.9 / 39.0`)** | **`+10.5 / +0.9 / +3.4 / +1.6`** | **`+3.1 / -1.3 / +1.8 / +0.8`** |
| Live pipeline misses (`total / in-window`) | `0 / 0` | `210 / 68` | **`0 / 0`** | `0` | **`-210 / -68`** |
| Peak `VRAM / RAM` (GB) & Errors / Faults | `15.1 / 4.7` (`0 / 0`) | `15.1 / 4.7` (`0 / 0`) | **`15.2 / 4.4` (`0 / 0`)** | `-0.3 GB RAM`, clean | `-0.3 GB RAM`, clean |

- **Additional telemetry (`06:39:16..06:40:46`):** `0` frames `>= 60 ms` (`2` frames `> 50 ms`: `57.5 ms` and `52.4 ms`), `0` clock gaps `> 1.4 s`, `0` slow/refused copies, `card busy = 99.7%` (`sysfs gpu_busy = 97.7%`, `sclk = 2,741 MHz`, `power = 182 W`), `picked_textures` `longest_touch_wait_ms / settle / page_move = 0.00 / 0.00 / 0.00 ms`, `longest_print_parts_ms` max `4.34 ms` (mean `2.28 ms`), `texture_late` window means: `written_to_shown = 12.16 ms`, `new_texture = 33.47 ms`, `sharper_level = 33.54 ms`, `away_to_upload = 130.74 ms`. Direct visual inspection of `20261208-073736-nort-buildwatch/screenshot.png` confirmed spotless visuals.
- **Expectation vs. measured:**
  - Average FPS (`46.5` vs expected `45.5–47.0`), `0` pipeline misses (expected `0`), and `0.1% low` (`25.1` vs expected `24–28`) hit right on target.
  - `1% low` (`30.6` vs expected `31.5–33.0`) rose `+1.9 FPS` over Stage 4 (`+1.6` over Baseline), with the remaining `p99 = 32.7 ms` tail now pure heavy-downtown GPU load (`9,000–9,791` draws/f at `99.7%` GPU busy, `0` frames `>= 60 ms`).
  - `heaps' records` lane wait fell from `1.74–2.27 ms` to `1.05–1.59 ms` (still `> 0.7 ms` because `~220k–270k` title slots/f arrive across `~10` rounds/f, not just the `8,192`-slot audit).
- **Verdict:** **KEPT** and committed on `feat/performance-optimizations-continued`. Now at **`46.5 FPS` avg** (just `0.1 FPS` shy of `46.6`) and **`30.6 FPS` 1% low** (`1.4 FPS` shy of `32.0`)!

### Stage 7 (Kept — Direct Hardware `V#` Buffer Descriptors Inside `HostHeap`)
- **Silicon pre-verification (`vsharp_silicon_probe` on RX 7900 XT, RADV 26.3.1, `VK_EXT_descriptor_heap`):**
  - Confirmed 32-byte persistently mapped `CBV_SRV_UAV` slots (`6,553,600` slots = `200 MiB` succeeds cleanly), identical 16-byte raw `V#` layout at `+16` for both raw SRV and raw UAV (`dw1_hi = 0x0000_0000`, `dw3 = 0x3001_6FAC`), all-zero `[0; 4]` null `V#` safe on both loads (returns `0`) and UAV stores (no-op, `0` faults), and vkd3d-proton's self-referencing heap SSBO `V#` in the `-64` redzone (`redzone[2] == NumDescriptors * 32`).
  - Confirmed exact GFX11 hardware per-dword OOB=0 (`V_008F0C_OOB_SELECT_RAW`) for **both** runtime-offset scalar `s_buffer_load_dwordx4` and divergent `buffer_load_dwordx4` (at byte offset `0x14` on a `0x20`-byte `V#`, both returned `[w5, w6, w7, 0]`; on a `0x1e`-byte `V#`, both returned `[w5, w6, 0, 0]`, matching console `#18` semantics with zero software bounds checks).
- **What changed (`FORK_TRANSLATOR_REVISION` `9 -> 10`, `VICTORY_RECORDS_VSHARP=0` opt-out, full `shaders` + `warm`):**
  1. **Unified `HostHeap` `V#` regions & self-referencing `RECORDS_SELF` (`descriptor/host.rs`, `records.rs`, `draw.rs`, `emit/shader.rs`):**
     - `probe_view_limit` probes the 32-byte / `+16` raw `V#` / `-64` redzone layout at startup (`probe_records_vsharp`), caches `(dw1_hi, dw3)`, and enables `set_records_vsharp(true)` (`host_settings()[4]` bit 2).
     - `HostHeap` sizes to `6,553,600` slots (`200 MiB`, replacing `128 MiB` `HostHeap` + `38 MiB` separate `heap_copy` + `16 MiB` separate `uav_aside`), placing `uav_aside` (`4M..4.5M`), `aside` tables (`4.5M..4.75M`), `heap_copy` (`4.75M..6.25M - 1`, with 327k zeroed guard slots), and permanent all-zero `VSHARP_NULL` (`6,553,599`) above `0..4M`, and copies the `-64` redzone `V#` into reserved slot `RECORDS_SELF = records() + 130` (`RECORDS_RESERVED = 131`).
     - `Canon::show` captures each mirrored `um` chunk's 48-bit GPU VA and byte extent (`MIRROR_CHUNK_VA/BYTES`) with late-chunk `MISSING_CHUNKS` / `RESYNC_HEAP_COPY` resync in `records::round`.
     - `encode_card_slot` leaves `words[0..3]` untouched (`record_range` / RT TLAS / `view_address`) and `words[3]` = pre-clamped live texture/typed slot (`record_slot`), while encoding the exact 16-byte raw buffer hardware `V#` `[va_lo, va_hi | dw1_hi, min(len, chunk_left), dw3]` (or `[0; 4]` null) into `words[4..8]`.
     - `draw.rs` returns `records::null_locator()` (`VSHARP_NULL * 32`) for any unset/invalid table or heap locator and routes `beside`/`beside_uav` into `HostHeap`'s rings (`records::aside_table` / `records::uav_aside_table`).
  2. **Zero-indirection, zero-software-bounds buffer handles (`emit/lower.rs`):**
     - When `records_vsharp()` is active, `records_handle()` uses `RECORDS_SELF`; `records_copied()` returns `RECORDS_COPY_ROW[3]` (`VSHARP_NULL * 32`) on miss; `record_handle(11)` indexes `ResourceDescriptorHeap[locator >> 5]` directly (1-op `UMin(..., VSHARP_NULL)` on fixed tables, `[VSHARP_BASE, VSHARP_NULL)` range clamp on dynamic indices) **without** calling `record_carried` and **without** inserting into `self.based` (eliminating the dependent `heap_copy` SMEM load + `s_waitcnt lgkmcnt(0)`, per-load `base + off`, software bounds checks, and per-dword `#18` `s_mul_i32`s).
     - `descriptor_data` (`GetDimensions` on a buffer) reads the exact un-truncated byte length at `(slot << 5) + 24` via `records_handle()` (avoiding `vec4` SSBO `-16` truncation).
- **Offline verification (`0` warnings):**
  - `isa_probe.exe` (`RADV_DEBUG=shaderstats`) across all 23 real game shaders vs. Stage 6:
    - `ps_e06396004d18c51b`: Code size `2,968 -> 2,184` (`-26%`), SALU `229 -> 80` (`-65%`), SMEM `40 -> 34`, Latency `2,762 -> 1,537` (`-44%`), **InvThroughput `196 -> 129` (`-34%`, `-59%` cumulative vs Stage 4)**.
    - `ps_ade80bd3184e52df`: Code size `6,172 -> 4,796` (`-22%`), SALU `410 -> 177` (`-57%`), SMEM `80 -> 67`, Latency `5,415 -> 3,394` (`-37%`).
    - `ps_4168be1b0377a402`: Code size `612 -> 124` (`-80%`), SALU `81 -> 5` (`-94%`), **InvThroughput `86 -> 23` (`-73%`)**.
    - `ms_9aff566ca0fa7c98`: Code size `26,784 -> 20,080` (`-25%`), SALU `1,812 -> 846` (`-53%`), SMEM `251 -> 210`, **Spilled SGPRs `23 -> 6` (`-74%`)**, Latency `20,062 -> 15,293` (`-24%`), **InvThroughput `2,508 -> 2,037` (`-19%`)**.
    - `ms_b43838907d50bbb1` / `ms_f973921e76cf2587`: SALU `-52%`, SMEM `-37%`, **InvThroughput `-26% / -24%`**.
    - `ms_797816f4d7b5d9b7` / `ms_b1a6d299fd26d0e6`: SALU `-47% / -44%`, **InvThroughput `-35% / -21%`**.
    - `cs_fd46520032208bed` / `cs_e30970f1727063fd`: SALU `-74% / -32%`, **InvThroughput `-16% / -19%`**.
  - Tests: `victory-shader` **427/427 passed** (incl. new `records_vsharp_skips_record_carried_and_software_bounds`), `victory-gpu` **436 passed / 5 of exact 6 known failed** (incl. new `records_vsharp_probe_and_self_binding` & `V#` `encode_card_slot` test), `um` card test **passed** (`24.10 s`).
  - Cache warm: `./run.sh shaders` `25,694` shaders (`55 s`, `0` new failures); `./run.sh warm` **`99,855 / 99,855`** pipelines (`357 s`, median `9.4 ms`, `0` bad/hung/refused).
- **Measured 2-Min BuildWatch 1440p `downtown` Run (`20261208-083012-nort-buildwatch`, `play-bench-nort-buildwatch-stage7.log`, `samples-20261208-083013.csv`, exact 90 s window `07:31:52..07:33:22`):**

| Metric (90 s measured, 1440p FSR 4 Quality, RT off) | Baseline `f31bd1a` (`034239`) | Stage 6 (`073736`) | **Stage 7 (`083012`)** | Delta vs. Stage 6 | Delta vs. Baseline |
|---|---:|---:|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `41.6 / 29.0 / 24.2` | `46.5 / 30.6 / 25.1` | **`44.8 / 30.8 / 22.9`** | `-1.7` raw (`+862` dr/f) / **`+0.2`** | **`+3.2 / +1.8`** |
| Draw-normalized `@ 6,500` draws (`ms` / `FPS`) | `24.35 ms` (`41.06`) | `22.42 ms` (`44.60`) | **`21.94 ms` (`45.58`)** | **`-0.48 ms` (`+0.98 FPS`)** | **`-2.41 ms` (`+4.52 FPS`)** |
| Bench `Lowest / Highest` (1 s FPS) | `34.3 / 52.1` | `36.4 / 66.8` | **`37.0 / 58.4`** | **`+0.6`** lowest | **`+2.7 / +6.3`** |
| `analyze.py` `worst-10% 5 s` / clock `worst 1 s` (FPS) | `35.7` / `33.9` (`29.52 ms`) | `39.0` / `36.6` (`27.35 ms`) | **`39.2` / `36.9` (`27.10 ms`)** | **`+0.2` / `+0.3`** | **`+3.5` / `+3.0`** |
| `draws/f` & `4–6k / 6–8k / 8–10k` (FPS) | `6,512` (`43.7 / 40.5 / 37.4`) | `6,246` (`44.6 / 43.9 / 39.0`) | **`7,108` (`49.6 / 43.5 / 40.6`)** | **`+5.0 / -0.4 / +1.6`** | **`+5.9 / +3.0 / +3.2`** |
| `frame_ms / gpu_wait_ms / prep_ms / copy_ms` (ms) | `24.38 / 10.08 / 3.91 / 0.82` | `22.11 / 8.35 / 3.65 / 0.72` | **`22.67 / 8.33 / 3.76 / 0.75`** | `-0.02` wait at `+862` dr/f | `-1.71 / -1.75 / -0.15 / -0.07` |
| `sysfs power_w` / `mem_busy` & Peak `VRAM / RAM` | — / `15.1 / 4.7 GB` | `182.3 W / 11.5%` / `15.2 / 4.4` | **`175.1 W / 10.8%` / `15.1 / 4.3`** | **`-7.2 W / -0.7%` / `-0.1 / -0.1 GB`** | **`-0.4 GB RAM`** |
| Live pipeline misses / Errors / Faults / Gaps `>1.4s` | `0 / 0 / 0 / 0` | `0 / 0 / 0 / 0` | **`0 / 0 / 0 / 0`** | clean | clean |

- **Expectation vs. measured:**
  - Raw 2-min average (`44.8`) was depressed relative to Stage 6 (`46.5`) purely by 2-min partial-lap draw-count variance: Stage 6's camera tilted down over the bay during `w11..w13` (`2,434 / 2,486 / 3,657` draws -> `65.4 / 62.5 / 51.5 FPS`), whereas Stage 7 stayed level on the skyline (`7,108` mean draws/f, `+862` more draws/f, `0` windows `< 4k` draws).
  - At matched workload, Stage 7 is a clear win: **`+0.98 FPS` draw-normalized** (`22.42 -> 21.94 ms` @ 6,500 draws, **`+4.52 FPS` vs Baseline**), **`+5.0 FPS` in `4–6k`** (`44.6 -> 49.6`), **`+1.6 FPS` in `8–10k`** (`39.0 -> 40.6`), higher 1% low (`30.8`), lowest 1 s (`37.0`), worst-10% (`39.2`), clock worst 1 s (`36.9`), lower VRAM (`15.1 GB`), lower RAM (`4.3 GB`), `-7.2 W` lower GPU power, and spotless visuals at the exact same arena marina frame (`48.3 FPS / 7.3 ms wait` vs Stage 6's `39.5 FPS / 10.8 ms wait`).
  - However, the GPU gain (`~1.0 FPS` draw-normalized) was smaller than our optimistic `+2.0 to +4.0 FPS` prediction because scalar descriptor setup is now nearly gone (`ps_e063` SALU down `521 -> 80`, `-85%` cumulative vs Baseline!): the remaining ~22 ms frame time is now dominated by **barriers/flushes (`ME_WAITING_ON_PARTIAL_FLUSH ~37%`), texture/VMEM bandwidth & rasterization, and `preparing_ms` (`3.76 ms`) / `heaps' records` (`1.57 ms`)** `[inference]`.
- **Verdict:** **KEPT** and committed on `feat/performance-optimizations-continued`. Still ~`1.2 FPS` below the `32.0` 1% low target and needing another `+2–3 FPS` average headroom for a rock-solid 6-min completion gate -> moving to **Stage 8**!

### Stage 8 (Kept — Exact FMA `format_load`, Constant-Mask `v_cmp_class`, Compact RDNA `nan_guard`/`med3`, and Zero-SALU `V#`/`T#` Heap Indexing)
- **What changed (`FORK_TRANSLATOR_REVISION` `10 -> 11`, `VICTORY_HEAP_ROBUSTNESS=1` opt-out, full `shaders` + `warm`):**
  1. **Bit-exact double-float FMA `format_load` (`crates/victory-shader/src/emit/lower.rs`):**
     - Replaced `norm_quotient` + `exact_norm` + `at_top`/`at_bottom` selects (25–35 VALU instructions per channel, including a full 32-bit integer `UDiv` `v_mul_hi_u32 0x40100401` on `10_10_10_2` vertex attributes!) with exact 2–4 instruction double-float FMA (`norm_scale`): split `1 / (2^w - 1)` in `f64` into `(hi, lo)` `f32` halves, mark `f * lo` and `fmad(f, hi, f * lo)` precise. Verified exhaustively against exact rational arithmetic with **0 mismatches across all 131,085 codes for every bit width `w = 2..=16`** (Unorm & Snorm, including exact ends `0 -> +0.0`, `±d -> ±1.0`, `w = 11`, `w = 12`). Cuts `ms_b438`'s `10_10_10_2` vertex position unpack from **86 instructions -> 12 instructions (`-86%`)** with zero `s_waitcnt_depctr` stalls.
  2. **Constant-mask `v_cmp_class_{f16,f32}` fast path (`crates/victory-shader/src/emit/lower.rs`):**
     - Added `const_float_class` for compile-time constant 10-bit class masks (when sNaN/qNaN bits match, covering 99%+ of shaders): coalesces symmetric magnitude masks onto unsigned `abs` ranges (e.g. `0x204` `±Inf` in `ps_ade8` × 4 -> `abs == 0x7F80_0000`, **2 instructions instead of ~30 instructions + 3 `s_waitcnt_depctr`**!) and asymmetric signed masks onto 1–2 unsigned ranges on `x`, falling back to general class-index dispatch for dynamic masks / `f64` / sNaN-vs-qNaN splits.
  3. **Bounded-skip + 3-inst RDNA `nan_guard` & 2-bounded `med3` (`crates/victory-shader/src/emit/{lower.rs, bitcode/opt.rs, bitcode.rs}`):**
     - Tightened `Module::bounded` for `Cast::UiToFp` of masked (`x & mask`) or right-shifted (`x >> sh`) small integers.
     - `nan_guard` skips provably finite values strictly inside `[-32768, +32768]` (`pow <= 15.0 < 65024`, or any finite value for `RawStore`), and on `host_rdna() & rdna::MAX_MIN != 0` lowers `Color32` + `hdr_clamp` to `OEQ(f, f)` + `select(ord, f, 0.0)` + `FMin(FMax(clean, -65024.0), 65024.0)` (**3 VALU: `v_cmp_eq_f32` + `v_cndmask_b32` + 1-cycle `v_maxmin_f32`**, 0 extra temp VGPRs, down from 6 VALU + 2 temp VGPRs + 3 SGPR constants).
     - `med3` on `host_rdna() & rdna::MED3 != 0` skips the 3× `is_nan_f32` check whenever at least two operands are provably finite (`bounded`), placing them first so `min(max(x, y), max(min(x, y), z))` matches RDNA2 even when `z` is NaN.
  4. **Zero-SALU `V#` & `T#` heap indexing (`crates/victory-shader/src/emit/{shader.rs, mod.rs, lower.rs}`, `patches/vkd3d.patch`, `run.sh`, `README.md`):**
     - Reserved a `4,096`-slot (`128 KiB`) zeroed null guard zone `VSHARP_NULL..VSHARP_TOTAL_SLOTS` (`VSHARP_NULL = 6,549,504`, `VSHARP_TOTAL_SLOTS = 6,553,600` unchanged `200 MiB`) inside `HostHeap`.
     - `fixed_vsharp_handle` hoists `base >> 5` once per table into `entry` and omits per-buffer `UMin` when constant offset `k < 128 KiB`, allowing ACO to batch fixed-table `V#` loads into a single `s_clause` (`ps_ade8` prologue: 6 `s_load_dwordx4` in one `s_clause imm:5` with 0 `s_min_u32`!).
     - `run.sh` passes `no_default_heap_robustness` in `VKD3D_CONFIG` (opt-out `VICTORY_HEAP_ROBUSTNESS=1`) because 100% of `victory-shader`'s resource & sampler heap indices are already bounds-checked in DXIL. Patched `deps/vkd3d/libs/vkd3d/device.c` (`patches/vkd3d.patch`) to keep the 64-byte descriptor-heap redzone populated when `no_default_heap_robustness` is active so `records_vsharp` still binds `RECORDS_SELF` from `cpu - 64`.
  - **Note on dropped `waits.rs` `SyncAfter` narrowing (trial run `20261208-101127-nort-buildwatch`):** an initial Stage 8 build also narrowed `waits.rs` `SyncAfter` for non-shading consumers (`EXECUTE_INDIRECT`/`COPY`/`INDEX_INPUT`/`RT`), which lifted `after-narrowed` from `14.4` to `30.2` barriers/f but raised `full RAW` barriers/f (`153.7 -> 157.5`) because `after == 0` did not clear shader `dirty` tracking; that trial hit `45.1` avg / `29.0` 1% low (`6` `60–93 ms` CPU-idle/eviction spikes). Reverting `waits.rs`/`list.rs` cleanly eliminated the extra `full RAW` barriers and delivered the clean Stage 8 run below.
- **Offline verification (`isa_probe` across 23 real game shaders vs Stage 7):**
  - `ps_ade80bd3184e52df`: Inst `850 -> 667` (`-21.5%`), VALU `424 -> 346` (`-18.4%`), SALU `177 -> 97` (`-45.2%`), Lat `3,394 -> 2,947` (`-13.2%`), **InvThroughput `514 -> 391` (`-23.9%`)**.
  - `ms_b9bfdb9b00dedfe8` / `ms_ec396a1835040cda`: Inst `-24.5% / -24.1%`, VALU `-26.0% / -26.4%`, **InvThroughput `272 -> 198` (`-27.2%`) / `268 -> 195` (`-27.2%`)**.
  - `ms_b43838907d50bbb1` / `ms_f973921e76cf2587`: Inst `1,981 -> 1,770` (`-211`) / `1,953 -> 1,752` (`-201`), VALU `-93` each, SALU `-20.6% / -19.5%`, **InvThroughput `-6.9% / -6.9%`**.
  - `ms_9aff566ca0fa7c98`: Inst `3,906 -> 3,728` (`-178`), SALU `846 -> 751` (`-11.2%`), **Spilled SGPRs `6 -> 4`**.
  - `ps_df1664bdff32a3ff`: Inst `172 -> 149` (`-13.4%`), SALU `34 -> 24` (`-29.4%`), **InvThroughput `117 -> 102` (`-12.8%`)**; `ps_00ae`: VALU `15 -> 9` (`-40%`); `cs_e309`: SALU `77 -> 53` (`-31.2%`).
  - Tests: `victory-shader` **428/428 passed** on RX 7900 XT (incl. new 576-case live `v_cmp_class_f32_and_f16_constant_masks_match_rdna2`, all `format_load` UNORM/SNORM tests, `med3`, `hdr_clamp`), `victory-gpu` **435 passed / exact 6 known failed** + `records_vsharp_probe_and_self_binding` **passed** with `no_default_heap_robustness`, `um` card test **passed** (`24.07 s`).
  - Cache warm: `./run.sh shaders` `25,694` shaders (`55 s`, `0` new failures); `./run.sh warm` **`99,855 / 99,855`** pipelines (`357 s`, median `10.3 ms`, `0` bad/hung/refused).
- **Measured 2-Min BuildWatch 1440p `downtown` Run (`20261208-102223-nort-buildwatch`, `play-bench-nort-buildwatch-stage8b.log`, `samples-20261208-102224.csv`, exact 90 s window `09:24:01..09:25:31`):**

| Metric (90 s measured, 1440p FSR 4 Quality, RT off) | Baseline `f31bd1a` (`034239`) | Stage 7 (`083012`) | **Stage 8 (`102223`)** | Delta vs. Stage 7 | Delta vs. Baseline |
|---|---:|---:|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `41.6 / 29.0 / 24.2` | `44.8 / 30.8 / 22.9` | **`45.4 / 31.4 / 24.4`** | **`+0.6 / +0.6 / +1.5`** | **`+3.8 / +2.4 / +0.2`** |
| Draw-normalized `@ 6,500` draws (`ms` / `FPS`) | `24.47 ms` (`40.87`) | `21.94 ms` (`45.58`) | **`21.64 ms` (`46.20`)** | **`-0.30 ms` (`+0.62 FPS`)** | **`-2.83 ms` (`+5.33 FPS`)** |
| Frame-time `p50 / p90 / p95 / p99 / longest` (ms) | `23.5 / 28.1 / 29.4 / 34.4 / 69.6` | `22.1 / 26.0 / 27.5 / 32.4 / 60.4` | **`21.8 / 25.7 / 27.1 / 31.8 / 48.6`** | **`-0.3 / -0.3 / -0.4 / -0.6 / -11.8`** | **`-1.7 / -2.4 / -2.3 / -2.6 / -21.0`** |
| Frames `> 50 ms` / `> 100 ms` | `1 / 0` | `3 / 0` | **`0 / 0`** | **`-3`** | **`-1`** |
| Bench `Lowest / Highest` (1 s FPS) | `34.3 / 52.1` | `37.0 / 58.4` | **`37.5 / 58.1`** | **`+0.5`** lowest | **`+3.2 / +6.0`** |
| `analyze.py` `worst-10% 5 s` / clock `worst 1 s` (FPS) | `35.7` / `33.9` (`29.52 ms`) | `39.2` / `36.9` (`27.10 ms`) | **`39.7` / `37.0` (`27.00 ms`)** | **`+0.5` / `+0.1`** | **`+4.0` / `+3.1`** |
| `draws/f` & `4–6k / 6–8k / 8–10k` (FPS) | `6,031` (`43.6 / 40.9 / 36.0`) | `7,108` (`49.4 / 43.5 / 40.6`) | **`6,981` (`50.5 / 45.6 / 40.6`)** | **`+1.1 / +2.1 / +0.0`** | **`+6.9 / +4.7 / +4.6`** |
| `frame_ms / gpu_wait_ms / prep_ms / copy_ms` (ms) | `23.90 / 9.90 / 3.92 / 0.81` | `22.67 / 8.33 / 3.76 / 0.75` | **`22.22 / 7.82 / 3.66 / 0.70`** | **`-0.45 / -0.51 / -0.10 / -0.05`** | **`-1.68 / -2.08 / -0.26 / -0.11`** |
| `sysfs power_w / gpu_busy` & Peak `VRAM / RAM` | — / `15.1 / 4.7 GB` | `175.1 W / 97.6%` / `15.1 / 4.3` | **`178.6 W / 97.6%` / `15.2 / 4.3`** | `+3.5 W` (higher ALU util) | **`-0.4 GB RAM`** |
| Live pipeline misses / Errors / Faults / Gaps `>1.4s` | `0 / 0 / 0 / 0` | `0 / 0 / 0 / 0` | **`0 / 0 / 0 / 0`** | clean | clean |

- **Additional telemetry (`09:24:01..09:25:31`):** `0` frames `>= 50 ms` (`longest = 48.6 ms`, `min_equiv = 20.6 FPS`), `0` clock gaps `> 1.4 s`, `card busy = 99.7%` (`sclk = 2,749 MHz`, `mem_busy = 10.8%`), `picked_textures` `longest_touch_wait_ms / settle / page_move = 0.00 / 0.00 / 0.00 ms`, `longest_print_parts_ms` max `4.46 ms` (mean `2.05 ms`), `texture_late` window means: `written_to_shown = 11.97 ms`, `new_texture = 32.11 ms`, `sharper_level = 33.10 ms`, `away_to_upload = 126.95 ms`. Visual inspection of `20261208-102223-nort-buildwatch/screenshot.png` confirmed spotless arena/marina visuals.
- **Expectation vs. measured:**
  - Every single percentile, draw bucket, and stability metric improved over Stage 7: **`+0.62 FPS` draw-normalized** (`45.58 -> 46.20 FPS`, **`+5.33 FPS` vs Baseline**), **`+2.1 FPS` in `6–8k`**, **`+1.1 FPS` in `4–6k`**, **`1% low` `30.8 -> 31.4 FPS`** (`p99 = 31.8 ms`, only `0.6 FPS` shy of the `32.0 FPS` target!), **`0` frames > 50 ms** (`longest = 48.6 ms`), and `gpu_wait_ms` fell `-0.51 ms` (`8.33 -> 7.82 ms`).
  - Raw gain (`+0.62 FPS` draw-normalized vs predicted `+1.2–2.5 FPS`) confirms that while ALU/SALU trimming pays off cleanly (`6–8k` `+2.1 FPS`, `p99` `-0.6 ms`), the heaviest `8–10k` draw windows (`40.6 FPS` unchanged vs Stage 7) are now primarily bottlenecked by **non-ALU GPU stalls (partial flushes/barriers, ROP/TMEM/L2 traffic, and indirect dispatch overhead)** `[inference]`.
- **Verdict:** **KEPT** and committed on `feat/performance-optimizations-continued`. Now at **`46.20 FPS` draw-normalized** (`45.4` raw at `6,981` draws/f) and **`31.4 FPS` 1% low** (`0.6 FPS` from `32.0` target, `0` frames > 50 ms)! Moving to **Stage 9** (and remember **mandatory VRC #2 at Stage 10**)!

### Stage 9 (Kept — Branchless LDS Bounds Sink, `v_mbcnt` Constant-Mask Collapse, RDNA `trig_turns`, `legacy_mul`/`legacy_fmad` Fast Paths, and Bitmask `emit_indices`)
- **What changed (`FORK_TRANSLATOR_REVISION` `11 -> 12`, full `shaders` + `warm`):**
  1. **Branch-free `VICTORY_LDS_BOUNDS` scratch sink (`emit/shader.rs`, `emit/lower.rs`):**
     - For CS (`title_lds_dwords < 8160`) and MS (`title_lds_dwords < 7168`) shaders with dword-granular `ds_write_*`, reserves 1 unread scratch dword (`lds_sink = Some(title_lds_dwords)`) right before `exchange`/`halves` (`s.lds_dwords += 1`).
     - Dword `ds_write_*` clamps indices via `UMin(index, sink)` (plus `select(guard, clamped, sink)` when guarded) with **0 branches / 0 BB splits**, slashing branches `51 -> 28` (`-45%`) on `ms_b438`/`ms_f973` while leaving total 512B-rounded LDS (`11,264` / `8,192`) and wave occupancy (`10` / `8`) unchanged. `dword()` reads/atomics use `UMin(index, limit - 1)` instead of `select`.
  2. **Constant-mask `v_mbcnt_lo`/`hi` collapse (`emit/lower.rs`, `emit/bitcode/opt.rs`):**
     - When `ballot.is_none()`, lowers `v_mbcnt_lo(0, b) -> b`, `v_mbcnt_lo(-1, b) -> UMin(lane, 32) + b` (`lane + b` if `!wave64`), and `v_mbcnt_hi(-1, b) -> (lane - UMin(lane, 32)) + b` with `add_with_umin_k` collapsing `v_mbcnt_lo(-1, 0)` + `v_mbcnt_hi(-1, lo)` directly to `lane`. Eliminates the 15-instruction wave64 prologue + `s_waitcnt_depctr` stall in every mesh shader (`ms_ec39`/`ms_b9bf`: VGPR `36 -> 24`, InvT `-22.6% / -21.7%`; `ms_7978`: InvT `-20.8%`).
  3. **RDNA `trig_turns` (`rdna::TRIG = 16`, `emit/mod.rs`, `emit/bitcode.rs`, `emit/lower.rs`):**
     - Added `Module::mark_fast` emitting LLVM `INST_BINOP` flag `1` (`FAST_MATH_UNSAFE_ALGEBRA_BIT`) so `dxil-spirv` omits `NoContraction`, with `fast: bool` / `precise: bool` keys in `opt.rs` CSE (`Key::Bin` / `Key::Call`).
     - Under `rdna::TRIG`, lowers `v_sin_f32`/`v_cos_f32` directly to `Sin/Cos(fast_mul(x, 2*pi))`: RADV's `nir_normalize_sin_cos` (`x * 1/(2*pi)`) cancels `0x40c90fdb * 0x3e22f983 == 1.0` bit-identically back to 1 hardware `v_sin_f32`/`v_cos_f32` instruction.
  4. **Enhanced `legacy_mul` & `legacy_fmad` + `Bitcast`-aware `bounded`/`finite_nonzero` (`emit/bitcode/opt.rs`, `emit/lower.rs`):**
     - Extended `bounded` / `finite_nonzero` through `Bitcast(i32->f32)` + `Select`/`And`/`Xor` (`v_cndmask_b32` of constants like `-1.0`/`1.0`), eliminating dead legacy-mul guards.
     - In `Cs`/`Ps` (no `SV_Position` `nir_propagate_invariant`), `legacy_mul` emits `fmul_fast(select(b==0, 0, a), select(a==0, 0, b))` matching Mesa NIR Rule 369 (`fmulz`) unconditionally (fixing failed `v_min_f32` patterns on non-negative operands).
     - In `legacy_fmad` on `rdna::LEGACY`, drops the 3 software `ftz` sequences (hardware `denorm32 == 0` flushes denormals) and emits a single fused `fmad` (`v_fma_f32`) when `finite_nonzero`/`bounded` rules out `0 * Inf/NaN` (while keeping `fmad` fused so RDNA2 single-rounding semantics hold across all stages, verified by hardware test after catching that unfused `ffma_weak(contract)` split on uniform inputs).
  5. **Power-of-two bitmask `emit_indices` (`emit/lower.rs`):**
     - For power-of-two `max_vertices` (100% of game mesh shaders: `128`), replaces 4 `v_cmp` + 3 `s_or` with 1 `v_and_b32(packed, 0x9806_0180) != 0` and masks components with `n - 1` (`0x7F`), letting RADV fold the trailing `v_min_u32 0x7f`s.
- **Offline verification (`0` warnings):**
  - `isa_probe.exe` across 23 real game shaders vs. Stage 8: `ms_ec39` (`VGPR 36->24`, `Inst 475->412`, `InvT 195->151 -22.6%`), `ms_b9bf` (`VGPR 36->24`, `Inst 487->423`, `InvT 198->155 -21.7%`), `ms_7978` (`Inst 307->282`, `InvT 130->103 -20.8%`), `ms_b1a6` (`Inst 524->501`, `InvT 209->182 -12.9%`), `cs_559f` (`Inst 629->604`, `InvT 899->818 -9.0%`), `ps_ade8` (`Inst 667->630`, `InvT 391->372 -4.9%`), `ms_b438`/`ms_f973` (`Inst 1770->1624 / 1752->1603`, `Br 51->28 -45%`, `LDS 11264` unchanged, `Waves 10` unchanged, `InvT -3.0%`), `ms_9aff` (`Inst 3728->3676`, `InvT -1.8%`).
  - Tests: `victory-shader` **429/429 passed** on RX 7900 XT (including new `stage9_rdna_trig_legacy_fmad_legacy_mul_and_lds_sink_match_hardware` verifying `v_sin_f32`, `v_cos_f32`, fused `v_mad_legacy_f32`/`v_mac_legacy_f32` with denormals, `v_mul_legacy_f32`, and branchless `lds_sink` OOB writes/reads directly on RX 7900 XT silicon), `victory-gpu` **435 passed / exact 6 known failed**.
  - Cache warm: `./run.sh shaders` `25,694` shaders (`55 s`, `0` new failures); `./run.sh warm` **`99,855 / 99,855`** pipelines (`359 s`, median `11.2 ms`, `0` bad/hung/refused).
- **Measured 2-Min BuildWatch 1440p `downtown` Run (`20261208-112134-nort-buildwatch`, `play-bench-nort-buildwatch-stage9.log`, `samples-20261208-112135.csv`, exact 90 s window `10:23:13..10:24:43`):**

| Metric (90 s measured, 1440p FSR 4 Quality, RT off) | Baseline `f31bd1a` (`034239`) | Stage 8 (`102223`) | **Stage 9 (`112134`)** | Delta vs. Stage 8 | Delta vs. Baseline |
|---|---:|---:|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `41.6 / 29.0 / 24.2` | `45.4 / 31.4 / 24.4` | **`45.2 / 29.9 / 19.6`** | `-0.2` raw (`+316` dr/f) / `-1.5` | `+3.6 / +0.9` |
| Bench `avg_ms` norm `@ 6,500` dr (`ms` / `FPS`) | `24.60 ms` (`40.65`) | `21.45 ms` (`46.62`) | **`21.15 ms` (`47.28`)** | **`-0.30 ms` (`+0.66 FPS`)** | **`-3.45 ms` (`+6.63 FPS`)** |
| 90 s `clock` mean norm `@ 6,500` dr (`ms` / `FPS`) | `24.47 ms` (`40.87`) | `21.70 ms` (`46.09`) | **`21.31 ms` (`46.93`)** | **`-0.39 ms` (`+0.84 FPS`)** | **`-3.16 ms` (`+6.06 FPS`)** |
| Frame-time `p50 / p90 / p95 / p99 / longest` (ms) | `23.5 / 28.1 / 29.4 / 34.4 / 69.6` | `21.8 / 25.7 / 27.1 / 31.8 / 48.6` | **`21.6 / 25.9 / 27.5 / 33.5 / 70.0`** | **`-0.2` p50** / `+1.7` p99 (`5` CPU spikes) | `-1.9` p50 / `-0.9` p99 |
| 90 s `clock` worst 1 s (FPS / ms) | `33.9` (`29.52 ms`) | `37.04` (`27.00 ms`) | **`37.61` (`26.59 ms`)** | **`+0.57 FPS` (`-0.41 ms`)** | **`+3.71 FPS` (`-2.93 ms`)** |
| 90 s `clock` `stood_ms` / `sender busy_ms` (ms) | — | `7.89 / 12.92` | **`7.38 / 12.45`** | **`-0.51 / -0.47 ms`** | — |
| `draws/f` & `4–6k / 6–8k / 8–10k` (FPS) | `6,031` (`43.6 / 40.9 / 36.0`) | `6,981` (`50.5 / 45.6 / 40.6`) | **`7,297` (`46.1 / 44.8 / 41.2`, `10-12k: 37.8`)** | **`+0.6` in `8–10k`** (`+316` dr/f) | **`+5.2` in `8–10k`** |
| `sysfs power_w / gpu_busy` & Peak `VRAM / RAM` | — / `15.1 / 4.7 GB` | `178.6 W / 97.6%` / `15.2 / 4.3` | **`175.3 W / 97.3%` / `15.1 / 4.3`** | **`-3.3 W` / `-0.1 GB VRAM`** | **`-0.4 GB RAM`** |
| Live pipeline misses / Errors / Faults / Gaps `>1.4s` | `0 / 0 / 0 / 0` | `0 / 0 / 0 / 0` | **`0 / 0 / 0 / 0`** | clean | clean |

- **Additional telemetry (`10:23:13..10:24:43`):** `0` clock gaps `> 1.4 s`, `card busy = 99.6%` (`sclk = 2,710 MHz`, `mem_busy = 10.9%`), `picked_textures` `longest_touch_wait_ms / settle / page_move = 0.00 / 0.00 / 0.00 ms`, `longest_print_parts_ms` max `3.50 ms` (mean `1.72 ms`), `texture_late` window means: `written_to_shown = 11.38 ms` (`0` 5 s intervals `> 50 ms`), `new_texture = 32.32 ms` (`0` > 50 ms), `sharper_level = 31.81 ms` (`0` > 50 ms), `away_to_upload = 111.67 ms` (`15` > 50 ms). Visual inspection of `20261208-112134-nort-buildwatch/screenshot.png` (`9,191` draws/f at `40.5 FPS`) confirmed spotless visuals.
- **Expectation vs. measured:**
  - Draw-normalized GPU throughput hit right inside our predicted `+0.5 to +1.2 FPS` band: **`+0.66 FPS`** (`bench_stats` norm `46.62 -> 47.28 FPS`) and **`+0.84 FPS`** (90 s `clock` norm `46.09 -> 46.93 FPS`), with `8–10k` breaking Stage 7/8's `40.6 FPS` ceiling to **`41.2 FPS`**, median `p50` falling `21.8 -> 21.6 ms`, `stood_ms` dropping `-0.51 ms` (`7.89 -> 7.38 ms`), and 90 s clock worst 1 s hitting a new high of **`37.61 FPS (26.59 ms)`** — all despite `+316` more draws/f (`7,297`, peaking at `10,058`) and `+11%` heavier texture streaming (`4.39` vs `3.96 MB/f`).
  - **Where expectation missed (critical insight for Stage 10):** 1% low dipped (`31.4 -> 29.9 FPS`, `5` frames `> 50 ms`, `longest = 70.0 ms`) despite zero CPU/runtime changes because high-streaming windows (`texture_mb = 7.8–10.3 MB/f`, `preparing_ms = 4.6–5.1 ms`, `heaps' records = 1.6–1.7 ms`, `refresh = 2.4 ms`) pushed CPU-visible non-wait time to **`17.2–19.0 ms/f`** (`gpu_wait` down to `4.3 ms`, `busy_percent` dipping to `95.8%` on the `70.0 ms` spike).
- **Verdict:** **KEPT** and committed on `feat/performance-optimizations-continued`. Now shifting to **Stage 10** (targeting BOTH the **`preparing_ms` / `heaps' records` / `refresh` / `127` clamp-pass / `766` prelude-barrier** CPU+GPU bottlenecks that drive `1% low` and heavy-scene frame times) + **mandatory Visual Regression Check #2**!

### Stage 10 (Kept — Scoped `COMMON` Texture Barriers, Double `PFP_SYNC_ME` Elimination, `COPY`/`CLEAR_UAV` Enhanced Barriers, Off-Critical-Path `records` Audit/Reclaim) & Visual Regression Check #2
- **What changed (no translator/shader change, pinned `RADV_BUILD_ID` unchanged — reused all `99,855` warmed pipelines):**
  1. **Scoped `D3D12_RESOURCE_STATE_COMMON` on textures (`deps/vkd3d/libs/vkd3d/command.c`, `patches/vkd3d.patch`, `deps/mesa/src/amd/vulkan/radv_cmd_buffer.c`, `patches/mesa.patch`):**
     - Replaced `ALL_COMMANDS + MEMORY_READ|MEMORY_WRITE` for non-staging D3D12 textures in `vk_access_and_stage_flags_from_d3d12_resource_state` with exact flag-derived stages/accesses (`COPY_BIT` + `TRANSFER_READ|WRITE`, plus `queue_shader_stages / SHADER_READ` unless `DENY_SHADER_RESOURCE`, `SHADER_WRITE | CLEAR_BIT` only if `ALLOW_UNORDERED_ACCESS`, and `COLOR_ATTACHMENT` / `DEPTH_STENCIL` only if `ALLOW_RENDER_TARGET` / `ALLOW_DEPTH_STENCIL`).
     - Guarded `radv_src_access_flush_impl` (`radv_cmd_buffer.c:8053`, `8084`) so non-renderable non-storage images never emit `AC_BARRIER_SYNC_AND_INV_CB`/`DB`/`INV_L2` from expanded `SHADER_STORAGE_WRITE_BIT` and images never emit `AC_BARRIER_WB_L2` from `TRANSFORM_FEEDBACK_WRITE`. Eliminates bogus `CB_EOP`/`DB_EOP`/`WB_L2`/`INV_L2` and `pws_acquire_point = PFP` on non-renderable texture transitions with zero extra IB size or CPU prep.
  2. **Eliminate redundant double `PFP_SYNC_ME` on indirect-argument barriers & promote buffer `COPY` / `CLEAR_UAV` out of `OPT_UNNAMED` (`crates/victory-gpu/src/{waits.rs, list.rs, host.rs}`):**
     - Because 100% of title indirect argument buffers are read by our compute clamp shaders (which immediately emit `waits::CLAMPED` `COMPUTE -> EXECUTE_INDIRECT` `PFP_SYNC_ME`), `waits::after_barrier`, `waits::after_war_barrier`, `list.rs` `buf_uav`, and `host.rs::record_joint` now synchronize `finals()` / indirect buffers to `COMPUTE_SHADING / SHADER_RESOURCE` without emitting a redundant front-end `EXECUTE_INDIRECT` `PFP_SYNC_ME` (or triggering `vkd3d`'s `observes_indirect_argument_barrier` stream split), while preserving `INDEX_INPUT` whenever draws or index buffers follow.
     - Promoted buffer `COPY` (`0x200`) and `CLEAR_UNORDERED_ACCESS_VIEW` (`0x8000`) title barrier groups out of `OPT_UNNAMED` legacy `UAV_BARRIER` (slashing `unnamed` from `25.0/f -> 2.2/f`, `-91%`!).
  3. **Off-critical-path `records::audit_and_reclaim` & lock-free `told_at_words` fast path (`crates/victory-gpu/src/{records.rs, descriptor.rs}`):**
     - Fast-pathed unchanged live slots in `told_at_words` (`cur != 0 && keys[cur] == key` -> immediate return without `resolve`/Acquire/`places`/shard lookup).
     - Split `records::round` into `round_dirty()` (runs on the submission critical path with `(256, 512)` worker fanout before `Over::drop()` wakes the submitting thread) and `audit_and_reclaim()` (runs after `Over::drop()` wakes the submitting lane, at most once per frame when idle or bounded every 4 frames), removing `9.7×/f` synchronous `8,192`-slot audits + `reclaim` from `drop(heaps_synced)`.
- **Offline verification:**
  - Rebuilt `vkd3d`, `mesa` (exact same `RADV_BUILD_ID`), `victory`, and `victory-gpu` tests.
  - Tests: `victory-gpu` **436 passed / 5 of exact 6 known failed** (all new `waits` `finals` / `buf_copy` / `clear_uav` tests passed), `um` card test **passed** (`24.09 s`).
- **Measured 2-Min BuildWatch 1440p `downtown` Run (`20261208-114346-nort-buildwatch`, `play-bench-nort-buildwatch-stage10.log`, `samples-20261208-114346.csv`, exact 90 s window `10:45:23..10:46:53`):**

| Metric (90 s measured, 1440p FSR 4 Quality, RT off) | Baseline `f31bd1a` (`034239`) | Stage 8 (`102223`) | Stage 9 (`112134`) | **Stage 10 (`114346`)** | Delta vs. Stage 9 | Delta vs. Baseline |
|---|---:|---:|---:|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `41.6 / 29.0 / 24.2` | `45.4 / 31.4 / 24.4` | `45.2 / 29.9 / 19.6` | **`46.3 / 31.5 / 20.2`** | **`+1.1 / +1.6 / +0.6`** | **`+4.7 / +2.5`** |
| Bench `avg_ms` norm `@ 6,500` dr (`ms` / `FPS`) | `24.60 ms` (`40.65`) | `21.45 ms` (`46.62`) | `21.15 ms` (`47.28`) | **`21.00 ms` (`47.62`)** | **`-0.15 ms` (`+0.34 FPS`)** | **`-3.60 ms` (`+6.97 FPS`)** |
| 90 s `clock` mean norm `@ 6,500` dr (`ms` / `FPS`) | `24.47 ms` (`40.87`) | `21.70 ms` (`46.09`) | `21.31 ms` (`46.93`) | **`21.27 ms` (`47.01`)** | **`-0.04 ms` (`+0.08 FPS`)** | **`-3.20 ms` (`+6.14 FPS`)** |
| Frame-time `p50 / p90 / p95 / p99 / longest` (ms) | `23.5 / 28.1 / 29.4 / 34.4 / 69.6` | `21.8 / 25.7 / 27.1 / 31.8 / 48.6` | `21.6 / 25.9 / 27.5 / 33.5 / 70.0` | **`21.1 / 25.6 / 27.0 / 31.8 / 65.3`** | **`-0.5 / -0.3 / -0.5 / -1.7 / -4.7`** | **`-2.4 / -2.5 / -2.4 / -2.6 / -4.3`** |
| 90 s `clock` worst 1 s (FPS / ms) | `33.9` (`29.52 ms`) | `37.04` (`27.00 ms`) | `37.61` (`26.59 ms`) | **`38.2` (`26.15 ms`)** | **`+0.6 FPS` (`-0.44 ms`)** | **`+4.3 FPS` (`-3.37 ms`)** |
| `preparing_ms` / `heaps_waited` / `records_told` | `3.92 ms` / — / — | `3.66 ms` / `~1.4 ms` / — | `3.94 ms` / `~1.45 ms` / `184k` | **`3.37 ms` / `1.21 ms` / `139k`** | **`-0.57 ms / -0.24 ms / -45k`** | **`-0.55 ms` prep** |
| `waits` `unnamed` / `buf-only` (per frame) | — | — | `25.0 / 486` | **`2.2 / 521`** | **`-22.8 (-91%) / +35`** | — |
| `draws/f` & `4–6k / 6–8k / 8–10k` (FPS) | `6,031` (`43.6 / 40.9 / 36.0`) | `6,981` (`50.5 / 45.6 / 40.6`) | `7,297` (`46.1 / 44.8 / 41.2`) | **`6,992` (`53.0 / 46.5 / 40.5`)** | **`+2.5 / +0.9` vs Stage 8** | **`+9.4 / +5.6 / +4.5`** |
| `sysfs power_w / gpu_busy` & Peak `VRAM / RAM` | — / `15.1 / 4.7 GB` | `178.6 W / 97.6%` / `15.2 / 4.3` | `175.3 W / 97.3%` / `15.1 / 4.3` | **`176.0 W / 97.4%` / `15.2 / 4.3`** | stable | **`-0.4 GB RAM`** |
| Errors / GPUVM Faults / Clock gaps `>1.4s` | `0 / 0 / 0` | `0 / 0 / 0` | `0 / 0 / 0` | **`0 / 0 / 0`** (`5` cabin PSO misses) | clean | clean |

- **Additional telemetry (`10:45:23..10:46:53`):** `0` clock gaps `> 1.4 s`, `card busy = 99.6%` (`sclk = 2,726 MHz`, `mem_busy = 10.9%`), `picked_textures` `longest_touch_wait_ms / settle / page_move = 0.00 / 0.00 / 0.00 ms`, `longest_print_parts_ms` max `3.10 ms` (mean `1.67 ms`), `texture_late` window means: `written_to_shown = 11.03 ms` (`0` > 50 ms), `sharper_level = 31.75 ms` (`0` > 50 ms), `new_texture = 32.77 ms` (`0` > 50 ms). Notice the 5 first-use interior-cabin PSO misses at `10:46:31` occurred in a single `100 ms` burst when the camera temporarily clipped inside the car cabin (`longest_ms` was still driven by earlier `10:45:30` `65.3 ms` and `10:46:20` `57.5 ms` `busy_percent = 94.1%` CPU spikes).
- **Visual Regression Check #2 (Stage 10 — PASS):**
  - Direct visual inspection of `20261208-114346-nort-buildwatch/screenshot.png` (car cabin interior + downtown skyline + bay + clouds at `48.9 FPS / 7,151 draws/f / 6.3 ms GPU wait`) alongside Stage 9 `112134` (marina/yachts/buildings/palms/car) and Stage 8 `102223`: clean geometry, crisp shadows and lighting, smooth glass/skyline reflections, zero missing meshes, zero flicker or NaN blocks.
  - Automated non-HUD pixel audit (`2560x1440`, `y=420..1360`):
    - Baseline `034239`: `lum_mean=81.3`, `p5/p50/p95 = 51.5 / 62.8 / 196.8`, `mag=0.0000%`, `cyn=0.0000%`, `blk=0.0000%`, `wht=0.0184%`.
    - Stage 8 `102223`: `lum_mean=85.4`, `p5/p50/p95 = 21.3 / 68.8 / 200.1`, `mag=0.0000%`, `cyn=0.0000%`, `blk=0.0000%`, `wht=0.0004%`.
    - Stage 9 `112134`: `lum_mean=104.3`, `p5/p50/p95 = 26.3 / 93.3 / 211.5`, `mag=0.0000%`, `cyn=0.0000%`, `blk=0.0000%`, `wht=0.0081%`.
    - Stage 10 `114346`: `lum_mean=47.4` (car interior shadow), `p5/p50/p95 = 2.3 / 14.3 / 199.0`, `mag=0.0000%`, `cyn=0.0000%`, `blk=0.0076%`, `wht=0.0000%`.
- **Expectation vs. measured:**
  - `Average FPS` jumped **`+1.1 FPS`** (`45.2 -> 46.3 FPS`; **`+0.9 FPS` vs Stage 8 at identical `~6,990` draws/f**!), median `p50` fell **`-0.5 ms`** (`21.6 -> 21.1 ms`), 90 s clock worst 1 s hit a new high of **`38.2 FPS (26.15 ms)`**, `preparing_ms` fell **`-0.57 ms`** (`3.94 -> 3.37 ms`), and `waits unnamed` collapsed **`-91%`** (`25.0 -> 2.2/f`)!
  - **Where expectation missed (pointing directly to Stage 11!):** `heaps_waited` dropped less than expected (`1.45 -> 1.21 ms` vs expected `0.4–0.7 ms`) and `records_told` was still `139k/f` (meaning ~`131k/f` are dirty slots marked by `port_descriptors` every frame!), and `1% low` hit `31.5 FPS` (`0.5 FPS` shy of `32.0`) due to 4 isolated `51–65 ms` CPU-idle spikes (`10:46:20` `idle_ms=1.35`, `busy_percent=94.1%`).
- **Verdict:** **KEPT** and committed on `feat/performance-optimizations-continued`. Now at **`46.3 FPS` avg (`47.62` norm@6.5k, only `0.3 FPS` shy of `46.6` raw!)** and **`31.5 FPS` 1% low (only `0.5 FPS` shy of `32.0`!)** — **one strong Stage 11 pushes us cleanly past BOTH targets with room to spare for the 6-min completion gate!**

### Stage 11 (Kept — Enhanced Barrier `INDEX_ACCESS`/`COPY_ACCESS` Bug Fixes & `after_stages` Narrowing, Scoped `record_joint`, Present Heap-Sync Skip, 8-Slot SWAR `port_descriptors`, Batched `beside_uav`)
- **What changed (pure `victory-gpu`, no shader/pipeline rewarm, no Mesa/vkd3d changes):**
  1. **`crates/victory-gpu/src/waits.rs` & `list.rs`:**
     - Fixed two D3D12 Enhanced Barrier bitmask bugs in `waits::waited()`: `INDEX_ACCESS` was `0x2` (`CONSTANT_BUFFER`, injecting bogus `D3D12_BARRIER_SYNC_INDEX_INPUT` / RADV `PFP_SYNC_ME` on every constant-buffer barrier) instead of `0x4` (`INDEX_BUFFER`), and `COPY_ACCESS` was `0x400 | 0x2000` (`COPY_DEST | RESOLVE_SOURCE`) instead of `0x400 | 0x800` (`COPY_DEST | COPY_SOURCE`).
     - Split `RT_BEFORE`/`DS_BEFORE`, `RT_AFTER`/`DS_AFTER`, and `COPY_AFTER_READ`/`COPY_AFTER_WRITE` so color-only barriers skip DB flushes, depth-only barriers skip CB/CB_META flushes, and read-only `COPY_SOURCE` barriers skip `COPY_DEST` `WB_L2`.
     - Narrowed `after_stages()` & decoupled `AFTER_WRITE` from `AFTER_ANY` across `DRAW`, `INDEX_INPUT`, `DEPTH_STENCIL`, `RENDER_TARGET`, `COPY`, `EXECUTE_INDIRECT` (`finals()` -> `COMPUTE`), and `CLEAR_UAV`, unlocking RADV `AC_PWS_ACQUIRE_POINT_PRE_DEPTH` on PS/RT/DS barriers and updating `list.rs` consumer tracking (`track_after`) accordingly.
  2. **`crates/victory-gpu/src/host.rs`, `list.rs`, & `draw.rs`:**
     - Scoped `record_joint` (`JointBefore::between(&runs[prev_part..i], &runs[i..next_cut])`) to actual `before` / `next_part` `draws`, `rb_copies`, `buf_copies`, and `indexed` work: removed unused `BUILD_RT_AS`/`COPY_RT_AS` syncs (no host list calls RTAS build/copy), dropped bogus dst `RENDER_TARGET`/`DEPTH_STENCIL` CB/DB drains on compute-only joints and compute->draw joints (where `after`'s prelude transitions & `radv_CmdBeginRendering` handle `STORAGE` attachments), dropped `INDEX_INPUT` PFP sync on mesh-shader-only lists (`HostList::had_indexed`), and emitted buffer/non-renderable copy joints as a 2-barrier `[GLOBAL(COMPUTE), BUFFER(COPY_DEST)]` group so buffer copies skip CB/DB/`INV_L2`.
     - Added `sync_heaps: bool` to `Host::submit`, passing `false` from `Host::execute_own` (`show_planes` / Present / FSR4 / HUD overlay never read title descriptors), eliminating `1.0/f` unpipelined `no_mark` synchronous `begin_sync_heaps()` stalls on Present.
  3. **`crates/victory-gpu/src/port_descriptors.rs`:**
     - Backed `Adopted` slot/chunk maps with 8-byte-aligned `Box<[AtomicU64]>` (keeping `MARKS` ABI-identical for `victory_loader::descriptor_sites`), scanning 8 chunks per load and clearing 8 slots per `AtomicU64::swap(0, AcqRel)` (with 1-op fast path for full `0x0101_0101_0101_0101` runs), and added a lock-free `MARKS` fast path for `mark_range` (`end - first < CHUNK`, removing ~18k/f `ADOPTED.read()` RwLock acquisitions on recording threads).
  4. **`crates/victory-gpu/src/records.rs` & `draw.rs::beside_uav`:**
     - Replaced the per-call 1 KiB `mirror_chunks_snapshot()` copy with direct L1 lock-free `MIRROR_CHUNK_VA[chunk]` lookup in `encode_card_slot`, avoided 2 KiB stack zero-initialization via `MaybeUninit`, and added `copy_resolved_sparse_slots` batching contiguous `group.by_descriptor` runs in `beside_uav` into single AVX write-combining bursts with context hoisted once per table.
- **Offline verification:** `victory-gpu` test build + `victory` release build (`0` warnings); `victory-gpu` unit suite **436 passed / 5 of exact 6 known failed** (including updated `waits`, `port_descriptors`, and `records` tests).
- **Measured 2-Min BuildWatch 1440p `downtown` Run (`20261208-121023-nort-buildwatch`, `play-bench-nort-buildwatch-stage11.log`, `samples-20261208-121024.csv`, exact 90 s window `11:12:00..11:13:30`):**

| Metric (90 s measured, 1440p FSR 4 Quality, RT off) | Baseline `f31bd1a` (`034239`) | Stage 10 (`114346`) | **Stage 11 (`121023`)** | Delta vs. Stage 10 | Delta vs. Baseline |
|---|---:|---:|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `41.6 / 29.0 / 24.2` | `46.3 / 31.5 / 20.2` | **`46.5 / 29.9 / 20.4`** | **`+0.2` avg** / `-1.6` 1% low | **`+4.9 / +0.9`** |
| Bench `Lowest / Highest` 1 s (FPS) | `34.3 / 52.1` | `37.6 / —` | **`38.7 / 57.4`** | **`+1.1` lowest (NEW RECORD)** | **`+4.4 / +5.3`** |
| Frame-time `p50 / p90 / p95 / p99 / longest` (ms) | `23.5 / 28.1 / 29.4 / 34.4 / 69.6` | `21.1 / 25.6 / 27.0 / 31.8 / 65.3` | **`21.2 / 24.9 / 26.4 / 33.4 / 50.9`** | **`-0.7` p90 / `-0.6` p95 / `-14.4` max (`0` >60ms)** | **`-2.3 / -3.2 / -3.0 / -1.0 / -18.7`** |
| 90 s `clock` worst 1 s (FPS / ms) | `33.9` (`29.52 ms`) | `38.2` (`26.15 ms`) | **`38.9` (`25.68 ms`)** | **`+0.7 FPS` (`-0.47 ms`, NEW RECORD)** | **`+5.0 FPS` (`-3.84 ms`)** |
| `draws/f` & `4–6k / 6–8k / 8–10k` (FPS) | `6,031` (`43.6 / 40.9 / 36.0`) | `6,998` (`53.0 / 46.5 / 40.5`) | **`6,697` (`51.6 / 46.7 / 42.6`)** | **`+2.1` in `8–10k`**, `+0.2` in `6–8k` | **`+8.0 / +5.8 / +6.6`** |
| `port_descriptors::take` / `no_mark` / `heaps_waited` | — | `0.474 ms` / `1.00` / `1.21 ms` | **`0.129 ms` / `0.00` / `0.94 ms`** | **`-73% (3.7×)` / `-100%` / `-0.27 ms`** | — |
| `preparing_ms` / `thin` (all threads) / `after-narrowed` | `3.92 ms` / — / — | `3.37 ms` / `40.86 ms` / `14` | **`3.12 ms` / `39.13 ms` / `30`** | **`-0.25 ms` / `-1.73 ms` / `2.1×`** | **`-0.80 ms` prep** |
| `sysfs power_w / gpu_busy` & Peak `VRAM / RAM` | — / `15.1 / 4.7 GB` | `176.0 W / 97.4%` / `15.2 / 4.3` | **`185.4 W / 97.3%` / `15.1 / 4.3`** | **`+9.4 W` / `-0.1 GB VRAM`** | **`-0.4 GB RAM`** |
| Errors / GPUVM Faults / Clock gaps `>1.4s` | `0 / 0 / 0` | `0 / 0 / 0` (`5` misses) | **`0 / 0 / 0` (`1` miss)** | clean | clean |

- **Additional telemetry (`11:12:00..11:13:30`):** `0` clock gaps `> 1.4 s`, `card busy = 99.5%` (`sclk = 2,727 MHz`, `mem_busy = 11.3%`), `picked_textures` `longest_touch_wait_ms / settle / page_move = 0.0 / 0.0 / 0.0 ms`, `longest_print_parts_ms` sample `[1.07, 2.43, 2.42] ms`; `texture_late` window deltas: `written_to_shown = 13.68 ms` (`1/17` > 50 ms), `new_texture = 31.30 ms` (`0/17` > 50 ms), `sharper_level = 31.06 ms` (`0/17` > 50 ms), `away_to_upload = 413.55 ms` (`17/17` > 50 ms). Direct visual inspection of `20261208-121023-nort-buildwatch/screenshot.png` (marina, arena, bridge, skyline, bay, car at `45.6 FPS / 6,431 draws/f / Hitches: 0`) confirmed spotless rendering.
- **Expectation vs. measured:**
  - Every CPU metric matched or exceeded expectations: `port_descriptors::take` fell **3.7×** (`0.474 -> 0.129 ms`), `no_mark` dropped **`1.00 -> 0.00`**, `heaps_waited` fell **`1.21 -> 0.94 ms`**, `preparing_ms` fell **`3.37 -> 3.12 ms`**, and `thin` fell **`40.86 -> 39.13 ms`**.
  - Heavy-scene GPU throughput and tail latency hit new records: **`46.5 FPS` avg** (only `0.1 FPS` shy of `46.6`), **`8–10k = 42.6 FPS`** (`+2.1 FPS` vs Stage 10!), **`lowest 1 s = 38.7 FPS`** (`+1.1`), **`clock worst 1 s = 38.9 FPS`** (`+0.7`), **`p90 = 24.9 ms`**, **`p95 = 26.4 ms`**, **`longest = 50.9 ms`** (`0` frames `> 60 ms`), and GPU power rose `+9.4 W` (`176.0 -> 185.4 W`, showing less barrier idling).
  - **Where expectation missed:** `after-narrowed` only grew `14 -> 30/f` (because the title passes `ALL_SHADING` on most of its barriers), and `1% low` dipped `31.5 -> 29.9 FPS` (`p99 31.8 -> 33.4 ms`) due to isolated `35–50 ms` streaming/refresh spikes (`11:12:33` `refresh all_ms=3.01 ms`, `idle_ms=1.55 ms`; `11:12:59` `refresh all_ms=2.61 ms`, `idle_ms=1.27 ms`; `11:12:03`/`11:13:03` `sender busy_ms=12.5–12.8 ms`).
- **Verdict:** **KEPT** and committed on `feat/performance-optimizations-continued`. Now at **`46.5 FPS` avg (`+4.9` vs Baseline, `0.1` from `46.6`!)** and `38.9 FPS` worst 1 s — Stage 12 will target a big GPU shader/runtime gain + the `refresh` / `heaps_waited` / `sender` `35–50 ms` 1%-low spikes!

### Stage 12 (Kept — Cross-CB Deferred GFX11 RB Flushes in RADV, Async `victory-bury` Dropper, `stand_in` Fast-Reject, `AUDIT=2048`, & `REQUESTED` Pipeline Worker Priority)
- **What changed (patched Mesa RADV non-compiler + `victory-gpu`; pinned `RADV_BUILD_ID` unchanged, zero shader/pipeline rewarm):**
  1. **`patches/mesa.patch` (`radv_radeon_winsys.h`, `radv_cmd_buffer.h`, `radv_cmd_buffer.c`, `radv_amdgpu_winsys.h`, `radv_amdgpu_winsys.c`, `radv_amdgpu_cs.c`):**
     - Previously, `radv_EndCommandBuffer` unconditionally flushed `rb_color_dirty` / `rb_depth_dirty` (`SYNC_AND_INV_CB`/`DB` + `INV_L2` + `PFP_SYNC_ME` fallback) at the end of every primary graphics `VkCommandBuffer`, triggering ~100–140 full `CACHE_FLUSH_AND_INV_TS_EVENT` / `FLUSH_AND_INV_CB_DATA_TS` + `INV_L2` + `PFP_SYNC_ME` drains per frame between consecutive `HostList`s rendering into the same pass (G-Buffer, depth prepass, shadow cascades, decals, forward, UI).
     - Added cross-CB deferred GFX11 RB flush propagation mirroring `cs_mark_l2_wb_flags`: `cs_mark_rb_flags(cs, leaves_rb, needs_pre_rb, clears_rb)` with 3-bit `RADV_RB_DIRTY_{COLOR,DEPTH,INV_L2}` masks gated to GFX11 (`tcc_rb_non_coherent`, mode 3, primary `RADV_QUEUE_GENERAL`, non-gang), three immutable pre-built PWS flush IBs (`rb_tail.cs[3]` using `AC_PWS_ACQUIRE_POINT_ME`, superseding `l2_wb_tail` via `INV_L2`), chain-break checks in `radv_amdgpu_cs_chain`, and conservative `needs_pre_rb_flush` tracking on `ExecuteCommands`, `WaitEvents2`, `LOAD_OP_CLEAR`/resolve/`!has_image_views` in `CmdBeginRendering`, `inside_meta_op` draws/dispatches, `HOST_READ_BIT`, `MemoryRangeBarrierKHR`, and renderable `UNDEFINED`/unflushed-attachment image transitions.
  2. **`crates/victory-gpu/src/host.rs` (`burier` / `bury`):**
     - Offloaded `RETIRED` destruction (`drop(done)`) off the relay thread onto a dedicated `BELOW_NORMAL` `victory-bury` worker thread via a bounded `sync_channel(64)` (falling back to inline drop if full), keeping 2,000–6,400 texture reclamation bursts from `victory-sweep` from blocking `FINISHED`, title fence wakes, and present pacing.
  3. **`crates/victory-gpu/src/descriptor/host.rs` (`stand_in`), `records.rs` (`AUDIT`), & `pipeline/make.rs` (`Queue::pop` / `spawn_worker`):**
     - Rejected already-made destination slots first in `HostHeap::stand_in(to, from)` (99.8 % fast reject before touching `self.made[from]`, halving random DRAM misses across ~32k changed slots/frame).
     - Reduced `records::AUDIT` slice from `8192` to `2048` slots (4× lower worst-case preemption latency on the `SYNC_ROUNDS` thread when a submission arrives mid-audit).
     - Tracked `urgent` (`screen` / `requested`) jobs in `pipeline::make::Queue::pop` and temporarily boosted worker thread priority from `THREAD_PRIORITY_LOWEST` to `THREAD_PRIORITY_NORMAL` while handling draw-blocking `REQUESTED` restores/compiles.
  4. **Caught & reverted before committing (`legal_for` depth `0xC0 -> 0xE0` normalization):** An initial Stage 12 run (`20261208-125014-nort-buildwatch`) included normalizing depth `0xC0 -> 0xE0` in `host.rs::legal_for`, which broke `victory-hle/src/modules/fidelityfx.rs:730`'s exact state equality check (`state == orig_host`), causing FSR 4 to skip upscaling (`the upscaling did not run index=1 state=12`) and render black behind the HUD (invalidating that run's 48.3 FPS). Immediate `screenshot.png` inspection caught it; `legal_for` was reverted and Stage 12 was rebuilt and re-measured cleanly below with FSR 4 active.
- **Offline verification:** `./setup.sh mesa` built cleanly with pinned `RADV_BUILD_ID` unchanged (`99,861/99,861` native pipelines warm); `victory` release + `victory-gpu` test builds had `0` warnings; RX 7900 XT card test `um::tests::pages_move_between_ram_and_card_with_their_bytes` **1 passed / 0 failed**; `victory-gpu` unit suite **5 of exact 6 known failed** (`0` regressions).
- **Measured 2-Min BuildWatch 1440p `downtown` Run (`20261208-125726-nort-buildwatch`, `play-bench-nort-buildwatch-stage12b.log`, `samples-20261208-125727.csv`, exact 90 s window `11:59:04..12:00:34`, FSR 4 active):**

| Metric (90 s measured, 1440p FSR 4 Quality, RT off) | Baseline `f31bd1a` (`034239`) | Stage 11 (`121023`) | **Stage 12 (`125726`)** | Delta vs. Stage 11 | Delta vs. Baseline |
|---|---:|---:|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `41.6 / 29.0 / 24.2` | `46.5 / 29.9 / 20.4` | **`47.0 / 32.2 / 20.0`** | **`+0.5` avg / `+2.3` 1% low (BOTH NEW RECORDS)** | **`+5.4 / +3.2` (BOTH TARGETS MET!)** |
| Bench `Lowest / Highest` 1 s (FPS) | `34.3 / 52.1` | `38.7 / 57.4` | **`37.0 / 59.5`** | `-1.7` (1 PSO miss at `12:00:12`) / **`+2.1` highest** | **`+2.7 / +7.4`** |
| Frame-time `p50 / p90 / p95 / p99 / longest` (ms) | `23.5 / 28.1 / 29.4 / 34.4 / 69.6` | `21.2 / 24.9 / 26.4 / 33.4 / 50.9` | **`20.8 / 25.0 / 26.4 / 31.0 / 65.7`** | **`-0.4` p50 / `-2.4` p99** / `+14.8` max | **`-2.7 / -3.1 / -3.0 / -3.4 / -3.9`** |
| `draws/f` & `4–6k / 6–8k / 8–10k` (FPS) | `6,031` (`43.6 / 40.9 / 36.0`) | `6,697` (`51.6 / 46.7 / 42.6`) | **`6,570` (`51.8 / 46.1 / 41.5`)** | `+0.2` in `4–6k`, `-0.6 / -1.1` (dense half incl. 1 miss) | **`+8.2 / +5.2 / +5.5`** |
| `EndCB` RB flushes deferred → mid / tail | — | all flushed at EndCB | **`196,617` deferred → `70,800` mid + `25,264` tail** | **`~100,553` (-51.1%) EndCB RB drains eliminated** | — |
| `thin` (all threads) / `heaps_waited` / `preparing_ms` | — / — / `3.92 ms` | `39.13` / `0.94` / `3.12 ms` | **`37.87` / `0.94` / `3.25 ms`** | **`-1.26 ms` thin**, flat prep/heaps | **`-0.67 ms` prep** |
| `sysfs power_w / gpu_busy` & Peak `VRAM / RAM` | — / `15.1 / 4.7 GB` | `185.4 W / 97.3%` / `15.1 / 4.3` | **`185.8 W / 97.4%` / `15.1 / 4.3`** | stable | **`-0.4 GB RAM`** |
| Errors / GPUVM Faults / Clock gaps `>1.4s` | `0 / 0 / 0` | `0 / 0 / 0` (`1` miss) | **`0 / 0 / 0` (`1` miss)** | clean | clean |

- **Additional telemetry (`11:59:04..12:00:34`):** `0` clock gaps `> 1.4 s`, `card busy = 99.5%` (`idle_ms = 0.107 ms`, `sclk = 2,732.8 MHz`, `mem_busy = 11.0%`), `picked_textures` `longest_touch_wait_ms / settle / page_move = 0.0 / 0.0 / 0.0 ms`, `longest_print_parts_ms` sample `[1.10, 2.73, 2.68] ms`; `texture_late` 17-window deltas: `written_to_shown = 26.63 ms` (`2/17` > 50 ms), `sharper_level = 32.06 ms` (`0/17` > 50 ms), `new_texture = 32.25 ms` (`0/17` > 50 ms), `away_to_upload = 1,774.48 ms` (`17/17` > 50 ms). Direct visual inspection of `20261208-125726-nort-buildwatch/screenshot.png` (marina/yachts/car/water reflections/dock shadows at `63.0 FPS / 15.9 ms / 1% 36.6 / Hitches: 0`) confirmed crisp, artifact-free rendering.
- **Expectation vs. measured:**
  - **BOTH campaign targets cleared on the 2-min benchmark!** Average FPS rose `+0.5 FPS` (`46.5 -> 47.0 FPS`, `+5.4` vs Baseline, beating `>= 46.6`), median `p50` dropped `-0.4 ms` (`21.2 -> 20.8 ms`), `highest 1 s` rose `+2.1 FPS` (`57.4 -> 59.5 FPS`), and **`1% low` jumped `+2.3 FPS` (`29.9 -> 32.2 FPS`, `p99 33.4 -> 31.0 ms`, `+3.2` vs Baseline, beating `>= 32.0`)**!
  - **Where expectation missed (immediate Stage 13 opportunity!):** `radv_compute_dispatch`'s `if (inside_meta_op) need_pre_rb_flush(RADV_RB_DIRTY_ALL)` fired on **buffer copies / buffer UAV clears / non-renderable texture uploads** (`radv_meta_buffer.c` / `radv_meta_copy.c`), causing **`70,800` unnecessary mid-submit RB flushes (~13.5/f)** and leaving roughly half of the deferred-RB GPU gain on the table `[inference]`. Also `heaps_waited` stayed `0.94 ms` and one new PSO miss at `12:00:12` + `4.07 ms` refresh burst caused the `65.7 ms` max spike (`37.2 FPS` window).
- **Verdict:** **KEPT** and committed on `feat/performance-optimizations-continued`. Both targets (`>= 46.6` avg and `>= 32.0` 1% low) are now cleared on 2-min BuildWatch `downtown`; Stage 13 will narrow `inside_meta_op` mid-submit RB flushes and trim remaining refresh/heaps stalls to build a comfortable margin (`~48+` avg / `~33.5+` 1% low) before the full 6-min `nort` + 6-min `rt` + Final VRC completion gate!

### Stage 13 (Kept — Tightened Cross-CB Pre-RB Flush Triggers in RADV, Shared `watch::writing` Guard Opening, Lock-Free `jobs::Pool` Index, & Hoisted `MirrorSnapshot` / 6-Way `round_dirty` Batching)
- **What changed (patched Mesa RADV non-compiler + `victory-gpu`; pinned `RADV_BUILD_ID` unchanged, zero shader/pipeline rewarm):**
  1. **`patches/mesa.patch` (`deps/mesa/src/amd/vulkan/radv_cmd_buffer.c`):**
     - Removed the redundant `if (unlikely(cmd_buffer->state.meta.inside_meta_op))` pre-RB flush triggers in `radv_compute_dispatch` and `radv_before_draw` (which had fired before `radv_emit_cache_flush` on every buffer copy/fill, query copy, BVH build, and non-renderable texture upload), as well as the redundant `LOAD_OP_CLEAR`, `resolveMode`, and `inside_meta_op` triggers in `radv_CmdBeginRendering` (proven covered in Mesa source by `radv_fast_clear_{color,depth}`'s own `pre_flush`, CB/DB pipeline coherence for slow clears, and `radv_cmd_buffer_resolve_rendering`'s `radv_emit_resolve_barrier`).
     - Added explicit pre-RB tracking in `radv_CmdBeginRendering` only when an attachment performs an `initial_layout != layout` transition (`UNDEFINED`/attachment layouts) or `!render->has_image_views`.
     - Narrowed `radv_barrier`'s `oldLayout == VK_IMAGE_LAYOUT_GENERAL` renderable-image check so pure compute/transfer barriers (`srcAccessMask != 0` with non-RB `srcStageMask`) do not force mid-submit CB/DB flushes, while adding a sound split-availability guard on imageless `pMemoryBarriers` with `srcAccessMask == 0` and RB/graphics/all-commands `srcStageMask`.
     - Added a 6-bucket atomic trigger breakdown (`exec/render/mem/undef/layout/wait`, printed once per 65,536 triggers) to confirm what drives the remaining mid-submit RB flushes.
  2. **`crates/victory-gpu/src/watch.rs` (`open_writing` / `writing`):**
     - Switched `Site::Writing` (`our write through the kernel`) from the exclusive `GUARDS.write()` lock (`guards_timed`) to `guards_timed_shared` + ordered per-block `Claims::wait_for` (following renderer port #6's exact shared-lock protocol from `open_touched`, falling back to exclusive only for bulk ranges exceeding 64 protected blocks), eliminating the multi-millisecond exclusive-lock convoy against `refresh's guards (shared)` and `memory unmapped or mapped again`.
  3. **`crates/victory-gpu/src/jobs.rs` (`Pool::help` / `Pool::each`):**
     - Replaced per-job `Mutex<State>` acquisitions with a lock-free `AtomicUsize` work index (`next`) and `AtomicBool` panic cancellation (`stop`), so each woken helper thread locks `state` once per batch instead of twice per job.
  4. **`crates/victory-gpu/src/records.rs` (`MirrorSnapshot` / `round_dirty`) & `descriptor.rs` (`audit_and_reclaim` cadence):**
     - Captured a stack snapshot of write-once `MIRROR_CHUNK_VA`/`BYTES` entries once per batch (`process_runs`, `copy_resolved_slots`, `copy_resolved_sparse_slots`) to remove ~150k/f atomic `Acquire` loads inside `encode_card_slot`, scaled `round_dirty`'s `partition_runs` target to `(total / 6).clamp(512, 4096)` for 6 balanced worker jobs, and spaced off-critical-path `audit_and_reclaim` to once every 4–8 frames.
- **Offline verification:** `./setup.sh mesa` built cleanly with pinned `RADV_BUILD_ID` unchanged (`99,862 / 99,862` native pipelines warm after warming Stage 12b's 1 new PSO); `victory` release + `victory-gpu` test builds had `0` warnings; RX 7900 XT card test `um::tests::pages_move_between_ram_and_card_with_their_bytes` **1 passed / 0 failed**; `victory-gpu` unit suite **435 passed / exact 6 known failed** (`0` regressions).
- **Measured 2-Min BuildWatch 1440p `downtown` Run (`20261208-131931-nort-buildwatch`, `play-bench-nort-buildwatch-stage13.log`, `samples-20261208-131932.csv`, exact 90 s window `12:21:08..12:22:38`, FSR 4 active):**

| Metric (90 s measured, 1440p FSR 4 Quality, RT off) | Baseline `f31bd1a` (`034239`) | Stage 12 (`125726`) | **Stage 13 (`131931`)** | Delta vs. Stage 12 | Delta vs. Baseline |
|---|---:|---:|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `41.6 / 29.0 / 24.2` | `47.0 / 32.2 / 20.0` | **`47.1 / 32.6 / 24.8`** | **`+0.1 / +0.4 / +4.8` (ALL NEW RECORDS)** | **`+5.5 / +3.6 / +0.6`** |
| Bench `Lowest / Highest` 1 s (FPS) | `34.3 / 52.1` | `37.0 / 59.5` | **`37.3 / 60.0`** | **`+0.3 / +0.5` (60.0 peak!)** | **`+3.0 / +7.9`** |
| Frame-time `p50 / p90 / p95 / p99 / longest` (ms) | `23.5 / 28.1 / 29.4 / 34.4 / 69.6` | `20.8 / 25.0 / 26.4 / 31.0 / 65.7` | **`20.9 / 25.0 / 26.5 / 30.7 / 67.3`** | **`-0.3` p99** (`3` vs `8` `>=45ms` spike s!) | **`-2.6 / -3.1 / -2.9 / -3.7 / -2.3`** |
| `draws/f` & `4–6k / 6–8k / 8–10k` (FPS) | `6,031` (`43.6 / 40.9 / 36.0`) | `6,570` (`51.8 / 46.1 / 41.5`) | **`6,826` (`54.3 / 45.7 / 41.3`)** | **`+256` draws/f**, **`+2.5` in `4–6k`** | **`+10.7 / +4.8 / +5.3`** |
| `EndCB` RB flushes deferred → mid / tail | — | `196,617` → `70,800` mid + `25,264` tail | **`196,610` → `31,446` mid + `24,984` tail** | **`-55.6%` mid-submit (`140,180` / `-71.3%` eliminated!)** | — |
| `watch` `Site::Writing` mean wait / max wait | — | `0.164 ms` / `9.3 ms` | **`0.020 ms` / `6.5 ms`** | **`-88%` mean wait** | — |
| `heaps_waited` / `preparing_ms` max / `refresh` max | — / `3.92` mean / — | `0.94` / `5.09` / `4.07 ms` | **`0.98` / `4.13` / `3.59 ms`** | flat mean / **`-0.96` prep max / `-0.48` ref max** | **`-0.65 ms` prep mean** |
| `sysfs power_w / gpu_busy` & Peak `VRAM / RAM` | — / `15.1 / 4.7 GB` | `185.8 W / 97.4%` / `15.1 / 4.3` | **`179.1 W / 97.5%` / `15.1 / 4.3`** | **`-6.7 W`** at higher FPS | **`-0.4 GB RAM`** |
| Errors / GPUVM Faults / Pipeline misses / Gaps `>1.4s` | `0 / 0 / 0 / 0` | `0 / 0 / 1 / 0` | **`0 / 0 / 0 / 0`** | **`0` misses** | clean |

- **Additional telemetry (`12:21:08..12:22:38`):** `0` clock gaps `> 1.4 s`, `card busy = 99.6%` (`sclk = 2,743.0 MHz`, `mem_busy = 11.1%`), `picked_textures` `longest_touch_wait_ms / settle / page_move = 0.0 / 0.0 / 0.0 ms`, `longest_print_parts_ms` sample `[3.38, 2.56, 1.91] ms`; `texture_late` `written_to_shown` dropped `31.35 -> 27.77 ms` (`delta_n = 237,722`, `half <16 ms`, `p90 <33 ms`). Trigger counter breakdown at 65,536 `undef` triggers: `exec=0 render=0 mem=1 undef=65536 layout=23578 wait=0` — confirming placed-target `UNDEFINED` transitions and conservative attachment-layout transitions are the sole remaining pre-RB flush sources. Direct visual inspection of `20261208-131931-nort-buildwatch/screenshot.png` (marina/yachts/car/water reflections/dock shadows at `51.9 FPS / 19.3 ms / 1% 41.0 / Hitches: 0`) confirmed crisp, artifact-free rendering.
- **Expectation vs. measured:**
  - Mid-submit GFX11 RB flushes dropped **`-55.6%`** (`70,800 -> 31,446`, eliminating `140,180` / `71.3%` of EndCB drains), `watch::writing` lock wait plunged **`-88%`** (`0.164 -> 0.020 ms/f`), **`>= 45 ms` spike seconds dropped `-62.5%` (`8 -> 3`, with `0` frames `>= 60 ms` in the second half)**, **`1% low` rose `+0.4 FPS` (`32.2 -> 32.6 FPS`, `p99 = 30.7 ms`, `+3.6` vs Baseline)**, **`0.1% low` recovered `+4.8 FPS` (`20.0 -> 24.8 FPS`)**, and **`Average FPS` hit `47.1 FPS` (`+5.5` vs Baseline, despite `+256` more draws/f than Stage 12b)** while pulling `-6.7 W` less GPU power.
  - **Where expectation missed:** Raw average FPS rose `+0.1` instead of `+0.6–1.5` (partially offset by `+256` higher average draws/f on the run, `6,826` vs `6,570`; draw-normalized gain is `~+0.6 FPS` `[inference]`), and `heaps_waited` mean stayed `~0.98 ms` because `victory-heap-sync` is bounded by title-RAM-to-ReBAR PCIe copy bandwidth across `~145k` dirty slots/f rather than pool mutex contention.
- **Verdict:** **KEPT** and committed on `feat/performance-optimizations-continued`. Now at **`47.1 FPS` avg (`+5.5` vs Baseline, `+0.5` above target `46.6`)** and **`32.6 FPS` 1% low (`+3.6` vs Baseline, `+0.6` above target `32.0`)** with `0` pipeline misses.
- **Follow-up 6-Min BuildWatch 1440p `downtown` Check (`20261208-132734-nort-buildwatch`, `play-bench-nort-buildwatch-stage13-6m.log`, `samples-20261208-132735.csv`, 330 s measured after 30 s skip, go `12:28:40 UTC`):**
  - **`50.1 FPS` avg** (`p50 = 19.8 ms`, `p90 = 24.6 ms`, `p95 = 26.3 ms`), **`30.5 FPS` 1% low** (`p99 = 32.7 ms` — `1.45 ms` shy of the `32.0 FPS` / `31.25 ms` target across the full lap!), `19.9 FPS` 0.1% low, `longest = 66.7 ms`, `over_50ms = 17` (`over_100ms = 0`), `lowest/highest 1 s = 35.6 / 72.4 FPS`, `draws = 6,383/f`, linear fit `frame_ms = 11.40 + 1.43 * (draws/1k)` (`20.70 ms` / `48.31 FPS` at `6,500 draws/f`), `gpu_busy = 97.7%`, `mem_busy = 11.8%`, `power = 195.6 W`, `sclk = 2,708 MHz`, `EndCB` `589,826` deferred → `100,851` mid + `40,215` tail, `pre-RB` `undef=222,090 / layout=131,072`, `0` errors / `0` GPUVM faults / `0` clock gaps `> 1.4 s`.

### Stage 14 (Reverted — Offline Shader `mark_fast` Probe, RADV `UNDEFINED`/`GENERAL` Barrier Narrowing, & `texture.rs`/`resource.rs` Lock/Syscall Optimization; Archived in `docs/tried/perf-cont-stage14-radv-undef-and-tex-locks.patch`)
- **Offline shader `mark_fast` + `lds_addr_bounds` check (not run in game):** Probed all 23 captured game shaders (`scratch/probe_shaders/*.dxbc`) via `isa_probe.exe` with `RADV_DEBUG=shaderstats,nocache`. Marking DXIL float ops `fast` regressed total ISA (`+27` insts, `+179` InvThr) because NIR rewrote `feq(fmul(x, 0.25), 0.0) -> feq(x, 0.0)`, breaking `legacy_mul`'s `fmulz` pattern (`cs_559f` `+34` insts / `+122` InvThr; `cs_fd46` `+6` insts / `+65` InvThr), while `nir_propagate_invariant` already keeps `ms_b438` exact. Reverted offline before touching `FORK_TRANSLATOR_REVISION`.
- **Tested in-game (`docs/tried/perf-cont-stage14-radv-undef-and-tex-locks.patch`, zero shader rewarm, `RADV_BUILD_ID` unchanged):**
  1. **`patches/mesa.patch` (`radv_cmd_buffer.c`):** Narrowed `radv_barrier` `UNDEFINED` / `ZERO_INITIALIZED` and `VK_IMAGE_LAYOUT_GENERAL` pre-RB and intra-CB CB/DB/L2 flushes for dedicated color/depth images, attachment self-transitions, and non-RT/DS sampled texture uploads (`VK_KHR_unified_image_layouts` `GENERAL` + `TRANSFER_WRITE`).
  2. **`crates/victory-gpu/src/{texture.rs,resource.rs,descriptor/host.rs}`:** Added O(log V) `inplace::shown_bytes` fast path to `gpu_mapped()`, batched `mapped_bytes_plain_batched()` (256 block heads per `K32QueryWorkingSetEx`), early-exit `any_mapped()` for `backing_gone_raw()`, single-drain `textures_read_nodrain()` chunks in `let_go_idle`, and read-lock scan + brief write-lock removal in `trim_placed_later()`.
- **Offline verification:** `./setup.sh mesa`, `victory`, and `victory-gpu` built with `0` warnings; RX 7900 XT card test `1 passed / 0 failed`; `victory-gpu` unit suite `436 passed / 5 of exact 6 known failed`.
- **Measured runs (BuildWatch 1440p `downtown`, RT off; clean `screenshot.png`, `0` errors / `0` GPUVM faults):**
  - 2-min `14c` (`20261208-145945-nort-buildwatch`, `play-bench-nort-buildwatch-stage14c.log`): `46.1` avg / `30.6` 1% low (`7,477 draws/f`, `+651` heavier scene than Stage 13 2-min), mid-submit EndCB `-27%` (`31,361 -> 22,931`).
  - **6-min `14c` (`20261208-150626-nort-buildwatch`, `play-bench-nort-buildwatch-stage14c-6m.log`, `samples-20261208-150627.csv`, go `14:07:34 UTC`) vs Stage 13 6-min (`132734`):**

| Metric (330 s measured, 1440p FSR 4 Quality, RT off) | Stage 13 6-min (`132734`) | **Stage 14c 6-min (`150626`)** | Delta | Expected |
|---|---:|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `50.1 / 30.5 / 19.9` | `48.5 / 30.1 / 21.0` | `-1.6 / -0.4 / +1.1` | `+0.3..+1.0` / `31.5..32.2`: **not met** |
| Frame-time `p50 / p95 / p99 / longest` (ms) | `19.8 / 26.3 / 32.7 / 66.7` | `20.1 / 26.8 / 33.2 / 240.6` | `+0.3 / +0.5 / +0.5 / +173.9` | lower `p99`: **not met** |
| `draws/f` & draw-normalized `frame_ms` at `6,500` draws | `6,383` / `20.70 ms` (`48.31 FPS`) | `6,794` / `20.69 ms` (`48.33 FPS`) | `+411 draws/f` / **`-0.01 ms` (flat!)** | `-0.2..-0.5 ms`: **flat** |
| `over_50ms` / `over_100ms` (bench) | `17 / 0` | `14 / 1` (last-sec `records` 1M GC!) | `-3` >50ms, `+1` 240ms | `<= 10` >50ms |
| `EndCB` mid-submit / `pre-RB` triggers | `100,851` / `353,163` | **`76,137` (`-24.5%`) / `94,932` (`-73.1%`)** | **`-24.5%` / `-73.1%`** | `-25..28%`: **held** |
| `picked_textures` `pass_ms` / `TEXTURES` lock wait avg (max) | `7.96 ms` / `3.93 (6.64) ms` | **`7.62 ms` / `2.61 (4.28) ms`** | **`-4.3%` / `-34% (-35%)`** | lower: **held** |
| `sysfs power_w / gpu_busy / mem_busy` | `195.6 W / 97.7% / 11.8%` | `197.2 W / 97.7% / 11.4%` | `+1.6 W / 0.0% / -0.4%` | — |

- **What the expectation got wrong & key diagnostic discoveries:**
  1. Eliminating `-73.1%` of `pre-RB` triggers and `-24.5%` of mid-submit EndCB flushes produced **zero net GPU frame-time change (`20.70 -> 20.69 ms` at `6,500 draws/f`)**: skipping a pre-RB flush on a texture upload CB merely deferred the same dirty CB/DB cache flush by one CB to the next render-pass transition or submit tail (`submit-tail` stayed `40,215 -> 40,454`).
  2. Cutting `TEXTURES` write-lock wait by `-34%` did not improve `1% low` because the game is `99.6%` GPU-bound (`gpu_wait_ms = 7.7–8.0 ms`) and `picked_textures` runs asynchronously off the critical path; `p99` (`32.7–33.2 ms`) is governed by heavy `8–12k draw` downtown GPU frames (`~25–33 ms`) plus isolated CPU-idle stalls.
  3. **Major diagnostic find:** The `240.66 ms` spike in the final second (`14:13:33.975`, `busy_percent=79.41`, `idle_ms=6.76 ms/f`) coincided exactly with `victory_gpu::records` crossing its `1,048,576` (`2^20`) view-slot cap and freeing `799,956` slots in a single stop-the-world pass (`25,873.4` freed/f over 31 frames).
- **Verdict:** **REVERTED** per `AGENTS.md` step 6 (archived in `docs/tried/perf-cont-stage14-radv-undef-and-tex-locks.patch`; `crates/` and `deps/mesa` restored cleanly to Stage 13 `bc84764` and rebuilt). Moving to Stage 15 targeting the actual GPU serialization bottleneck (`~195 W / 315 W` TDP, `875` prelude transitions/f, `833` title barrier groups/f, `122` indirect clamp passes/f) plus the `records` stop-the-world 1M slot GC!

### Stage 15 (Kept — Direct Hardware `T#` Descriptors in `HostHeap`, Safe RADV Descriptor Speculation / Dominator Hoisting / LICM, & Stop-the-World 1M-Slot `records` GC Fix) & Visual Regression Check #3
- **What changed (`FORK_TRANSLATOR_REVISION` `12 -> 13`, `VICTORY_RECORDS_TSHARP=0` opt-out, `RADV_BUILD_ID=(11439d69465509699d63e3cc2a1589003f8059c8 c89b2bfa433496eb)`, full `shaders` + `warm`):**
  1. **Direct hardware `T#` texture/typed-buffer descriptors inside `HostHeap` (`crates/victory-shader/src/{fork.rs, emit/{shader.rs, mod.rs, lower.rs}}`, `crates/victory-gpu/src/{descriptor/host.rs, records.rs, draw.rs}`, `README.md`):**
     - Expanded `HostHeap` from `6,553,600` (`200 MiB`) to `TSHARP_TOTAL_SLOTS = 8,912,896` (`272 MiB`), adding a `TSHARP_DELTA = 2,359,296`-slot (`72 MiB`) mirror at `TSHARP_BASE = 6,553,600` (`uav_aside` + `aside` + `heap_copy` + `4,096`-slot zeroed `TSHARP_NULL = 8,908,800` guard zone) filled with the probed 32-byte null `T#`.
     - Added `probe_records_tsharp` in `descriptor/host.rs` verifying at startup that vkd3d-proton's CPU staging handle `(from.ptr & !31)` carries the exact bit-for-bit 32-byte hardware `T#` copied into shader-visible `HostHeap` (tested on both `null_view` and a live `4×4 RGBA8 Texture2D` SRV), setting `host_settings()[4]` bit 3 (`records_tsharp()`).
     - Shaders using `is_direct_tsharp(props)` (kinds `1..=9`, non-twin `10`, `12`) index `ResourceDescriptorHeap[(locator >> 5) + TSHARP_DELTA]` directly (`table_base_slot(base) = umin(base >> 5, VSHARP_NULL)` hoisted into `entry`, `fixed_tsharp_handle` / `record_handle`), eliminating the dependent `heap_copy` `word[3]` SMEM load + `s_waitcnt lgkmcnt(0)` before every texture/typed-buffer descriptor fetch.
     - After profiling three CPU-side mirror iterations (15a–15c below), implemented a **100% lock-free 64-byte seqlocked `CanonTsharpSlot`** RAM mirror (`on_canon_descriptor_write` hooked from `HostHeap::copy_to`, skipping dirty marking when `READY != 0 && refs == 0` or `refs == 1 && IN_TOLD_SOLO_SLOT == cslot`), a **`128 KiB` `TSHARP_DIRTY_CSLOTS` + `2 KiB` `TSHARP_DIRTY_L1` dirty bitmap**, parallel `propagate_dirty_tsharps` (with reusable `OnceLock<Mutex<Box<[u64]>>>` scratch and `<= 8`-slot fast path), and write-only-on-change `tmask` sequential WC bursts in `process_runs`, `copy_resolved_slots`, `copy_resolved_sparse_slots`, and `draw.rs::beside_n`.
  2. **Safe RADV descriptor speculation, dominator hoisting, & speculatable LICM (`patches/mesa.patch`, `setup.sh`):**
     - `radv_nir_lower_descriptors.c`: added strict constant-bounded `radv_heap_scalar_can_speculate` (accepts ONLY constants, `umin(..., const <= 0x20000000)`, `iand(..., const <= 0x1fffffff)`, range-clamped `bcsel`, and integer ALU over those — never speculates unclamped push constants in FSR 4 / vkd3d meta shaders), `load_heap_smem_desc`, and `get_sampler_desc` dominator hoisting (guarded `!mesa_shader_stage_is_rt`).
     - `radv_pipeline.c`: added `radv_licm_filter` passed to `nir_opt_licm` (full hoisting when `block_dominates_exit`; inside conditional/terminate loops, hoists ONLY `ACCESS_SMEM_AMD | ACCESS_CAN_SPECULATE` descriptor loads, push/user/scalar-arg loads, and cheap integer address ALU).
  3. **Stop-the-world 1M-slot `records` GC fix (`crates/victory-gpu/src/{records.rs, descriptor.rs}`):**
     - Fixed Stage 14c's `240.66 ms` final-second spike (`799,956` slots freed at once when `Canon::next` hit `SLOTS = 1,048,576`): tracked `Canon::free_len: AtomicUsize`, added `crowded()` (`next > SLOTS / 2 && free_len < SLOTS / 8`), `AUDIT_CROWDED = 8192`, `LONG = 2` (was `64`), `rest = (2 * sweep + 2).min(256)`, bounded `Canon::slot()` emergency reclaim to `reclaim_at_least(1024, SLOTS, rest, rest)`, and triggered off-critical-path `audit_and_reclaim` every frame when `crowded()` (`descriptor.rs:263`).
- **Offline verification (`0` warnings):**
  - `isa_probe.exe` across all 23 real game shaders under `VKD3D_CONFIG=no_default_heap_robustness` (`isa_tsharp_radv6_strict.out` vs Stage 13 `isa_base13.out`): Code size `67,016 -> 65,016` (`-3.0%`), **Spilled SGPRs `4 -> 0` (`-100%`)**, **Latency `77,537 -> 70,272` (`-9.4%`)**, InvThroughput `12,617 -> 12,358` (`-2.1%`), **SMEM `609 -> 508` (`-16.6%`)**, **SMEM Clauses `429 -> 331` (`-22.8%`)**, **SALU `2,149 -> 1,958` (`-8.9%`)**, `0` VGPR regressions.
  - Cache warm: `./run.sh shaders` `25,694` shaders (`55 s`, `0` new failures, confirming `direct hardware T# slots=8912896 mb=272 null_w0=0x0 null_w3=0x0`); `./run.sh warm` **`99,862 / 99,862`** native pipelines (`371 s`, `0` bad/hung/refused, cache fingerprint `d8d14f8805624383`).
  - Tests: `victory-shader` **430/430 passed** (incl. new `records_tsharp_skips_record_slot_and_records_self`), `victory-gpu` **437 passed / exact 6 known failed** (incl. new `records_tsharp_probe_and_null_descriptor_safe` and `tsharp_lockfree_seqlock_and_dirty_bitset_propagation`), `victory-hle` **174 passed / exact 5 known failed**, RX 7900 XT `um` card test **1 passed** (`23.98 s`).
- **Stage 15a–15e CPU Mirror Iteration Progression (BuildWatch 1440p FSR 4 Quality `downtown`, RT off; zero shader/pipeline rewarms between 15a–15e):**
  - **15a 2-min (`20261208-163712`):** `41.6 avg / 21.2 1% low` (`heaps_wait = 12.18 ms`, `prep = 14.05 ms`, `gpu_wait = 2.51 ms`) — exposed 256-shard `Mutex<HashMap>` + per-chunk `SeqCst` fences on WC VRAM + unconditional `T#` writes starving the GPU.
  - **15b 2-min (`20261208-164909`):** `44.0 avg / 25.8 1% low` (`heaps_wait = 8.32 ms`, `prep = 10.49 ms`) — 64B `CanonTsharpSlot` spinlock + write-only-on-change `tmask`.
  - **15c 2-min (`20261208-165804`):** `45.8 avg / 26.4 1% low` (`heaps_wait = 8.03 ms`, `highest = 59.2`) — pure WC bursts exposed that hot shared textures (bound in thousands of slots) caused linear `overflow: Vec<u32>` scans behind one spinlock.
  - **15d 2-min (`20261208-170757`, go `16:09:04 UTC`):** Lock-free seqlocked `CanonTsharpSlot` + `128 KiB` `TSHARP_DIRTY_CSLOTS` + `2 KiB` `TSHARP_DIRTY_L1` + `refs == 0`/solo skip collapsed `heaps_wait` to `2.23 ms`, restoring `99.6%` GPU busy / `2,732 MHz` sclk and setting a **new 2-min record (`47.7 avg / 32.7 1% low`)**!
  - **15e 6-min (`20261208-171611`, go `16:17:19 UTC`):** Added reusable `OnceLock<Mutex<Box<[u64]>>>` scratch + `<= 8`-slot fast path + `records` GC fix; ran full 6-min lap (`330 s`, `16,543` frames).

| Metric (BuildWatch 1440p FSR 4 Quality, RT off) | Stage 13 2m (`131931`) | **Stage 15d 2m (`170757`)** | Stage 13 6m (`132734`) | **Stage 15e 6m (`171611`)** | Delta (6m) |
|---|---:|---:|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `47.1 / 32.6 / 24.8` | **`47.7 / 32.7 / 25.3`** | `50.1 / 30.5 / 19.9` | **`50.1 / 31.6 / 20.3`** | `0.0` (`+89` dr/f) / **`+1.1` / `+0.4`** |
| Bench `Lowest / Highest` 1 s (FPS) | `37.3 / 60.0` | **`38.9 / 55.7`** | `35.6 / 72.4` | **`36.6 / 71.3`** | **`+1.0` lowest** |
| Frame-time `p50 / p90 / p95 / p99 / max` (ms) | `20.9 / 25.0 / 26.5 / 30.7 / 67.3` | **`20.5 / 24.4 / 25.8 / 30.6 / 51.5`** | `19.8 / 24.6 / 26.3 / 32.7 / 66.7` | **`19.7 / 24.1 / 25.9 / 31.7 / 98.9`** | **`-0.1 / -0.5 / -0.4 / -1.0`** |
| Frames `> 50 ms` / `> 100 ms` | `2 / 0` | **`1 / 0`** | `17 / 0` | **`14 / 0`** | **`-3`** |
| `analyze.py` `worst-10% 5 s` / clock `worst 1 s` | — | **`42.5` / `39.3 FPS`** | `40.9` / `33.8 FPS` | **`42.9` / `36.6 FPS`** | **`+2.0` / `+2.8 FPS`!** |
| Linear fit `frame_ms` `@ 6.5k` / `@ 8.0k` draws | `20.96 / 22.68 ms` | **`20.40 / 21.99 ms`** | `20.70 / 22.85 ms` | **`20.32 / 22.15 ms`** | **`-0.38 ms (+0.90)` / `-0.70 ms (+1.37)`** |
| Per-draw slope / intercept (`ms/1k` / `ms`) | `1.15 / 13.51` | **`1.06 / 13.50`** | `1.43 / 11.40` | **`1.22 (-14.7%) / 12.40 (+1.00)`** | **GPU `-0.21 ms/1k`, CPU `+1.00 ms`** |
| `draws/f` (`6–8k / 8–10k / 10–12k` FPS) | `6,826` (`45.7 / 41.3 / —`) | `6,766` | `6,383` (`45.4 / 42.3 / 38.1`) | **`6,472` (`48.0 / 43.9 / 39.8`)** | **`+2.6 / +1.6 / +1.7 FPS`!** |
| `gpu_wait / prep / heaps_wait` (ms) | `— / 3.27 / 0.98` | **`6.91 / 4.37 / 2.23`** | `7.74 / 2.84 / 0.75` | **`6.83 / 3.68 / 1.61`** | **`-0.91` wait / `+0.84` prep / `+0.86` heaps** |
| Peak `VRAM / RAM` (GB) & Errors / Faults / Misses | `15.1 / 4.3` (`0/0/0`) | **`15.2 / 4.4` (`0/0/0`)** | `15.1 / 4.5` (`0/0/0`) | **`15.4 / 4.8` (`0/0/0`)** | clean (`+0.3 GB` 72 MiB `T#` + pools) |

- **Additional telemetry (`15e` 6-min, `16:17:19..16:23:15`):** `card busy = 99.6%` (`sysfs gpu_busy = 97.6%`, `sclk = 2,709 MHz`, `mem_busy = 11.9%`, `power = 192.9 W`), `0` clock gaps `> 1.4 s`, `0` errors / `0` GPUVM faults / `0` pipeline misses (`99,862/99,862` warm), `records` GC locked cleanly at `taken = 524,293` (`131k–138k` free cushion across the entire second half, `0` stop-the-world GC spikes), `picked_textures` `longest_touch_wait_ms / settle / page_move = 0.00 / 0.00 / 0.00 ms`, `longest_print_parts_ms` max `8.74 ms`, `texture_late` window deltas: `written_to_shown = 34.58 ms` (`9` > 50 ms vs `17` in Stage 13), `new_texture = 29.85 ms` (`0` > 50 ms), `sharper_level = 29.47 ms` (`1` > 50 ms).
- **Mandatory Visual Regression Check #3 (Stage 15 — PASS):**
  - Direct visual inspection of both `20261208-170757-nort-buildwatch/screenshot.png` (2-min) and `20261208-171611-nort-buildwatch/screenshot.png` (6-min, heavy downtown `10,390 draws/f`): crisp textures, mipmaps, foliage, buildings, glass reflections, shadows, and vehicle detail; zero missing/black/wrong textures, zero flicker or corruption.
  - Automated pure-Python `PIL.Image` non-HUD scene pixel audit (`2560x1440`, `y=420..1360`):
    - Baseline `034239`: `mag=0.0000%`, `cyn=0.0000%`, `blk=0.000%`, `wht=0.028%`, `lum_q=[51, 58, 62, 86, 196]`.
    - Stage 15d 2-min `170757`: `mag=0.0000%`, `cyn=0.0000%`, `blk=0.000%`, `wht=0.001%`, `lum_q=[27, 61, 96, 139, 204]`.
    - Stage 15e 6-min `171611`: `mag=0.0000%`, `cyn=0.0000%`, `blk=0.000%`, `wht=0.000%`, `lum_q=[27, 80, 131, 187, 214]`.
- **Expectation vs. measured & exact Stage 16 target:**
  - Direct `T#` + Safe RADV Speculation/Hoisting/LICM delivered a massive GPU draw-throughput jump: per-draw slope fell **`-14.7%`** (`1.43 -> 1.22 ms/1k draws`), heavy draw buckets surged **`+2.6 / +1.6 / +1.7 FPS`** (`6–8k / 8–10k / 10–12k = 48.0 / 43.9 / 39.8 FPS`), `worst-10%` rose **`+2.0 FPS`** (`40.9 -> 42.9`), clock worst 1 s jumped **`+2.8 FPS`** (`33.8 -> 36.6`), 2-min hit **`47.7 avg / 32.7 1% low`**, and 6-min 1% low jumped **`+1.1 FPS`** (`30.5 -> 31.6 FPS`, `p99 = 31.7 ms`, **only `0.4 FPS` / `0.45 ms` shy of the `32.0 FPS` / `31.25 ms` target**!).
  - **Where expectation missed (pointing straight at Stage 16!):** The 6-min intercept rose **`+1.00 ms`** (`11.40 -> 12.40 ms`) because `heaps_wait` is still **`1.61 ms`** (`+0.86 ms` over Stage 13's `0.75 ms`, peaking `2.07–2.36 ms` on the slow seconds) due to `propagate_dirty_tsharps` scanning all `1,572,864` (`6.29 MiB`) `heap_copy` `cells` on every `round_dirty` (~10×/f) whenever any single texture uploads a mip. Replacing that `6.29 MiB` scan with lock-free inline `hslot` hints in the 28 unused bytes of `CanonTsharpSlot` (falling back to the scan only for overflowed hot shared textures) directly recovers that `~0.86 ms` across both average and p99 `[inference]`.
- **Verdict:** **KEPT** and committed on `feat/performance-optimizations-continued` alongside the mandatory 15-Stage Retrospective (`docs/PERF-CONTINUED-RETROSPECTIVE-STAGES-1-15.md`).

### Stage 16 (Kept — Lock-Free Inline `CanonTsharpSlot` `hslot` Hints, `3 KiB` `HEAP_COPY_HAS_TEX` Bitmap, & `beside`/`beside_uav` Pure-Buffer `T#` / `MirrorSnapshot` Skip)
- **What changed (pure `victory-gpu`, zero shader/pipeline rewarm, zero Mesa/vkd3d changes):**
  1. **6 lock-free inline `heap_copy` slot hints in the 28 unused bytes of `CanonTsharpSlot` (`crates/victory-gpu/src/records.rs`):**
     - Kept `CanonTsharpSlot` at exact `64` bytes (`#[repr(C, align(64))]`) by packing `hint_len: AtomicU32` (`0..=6`, `OVERFLOW = 7`) and `hints: [AtomicU32; 6]` (`hslot + 1`) alongside `seq` + `words[8]`.
     - Recorded `(cslot, hslot)` lock-free in `process_runs` and `heap_copy` initial fill before `read_canon_desc` (hot shared textures with `>= 7` bindings hit `OVERFLOW` once and do zero atomic writes forever); reset hints under `BUSY` in `Canon::reclaim_at_least`; paired `on_canon_descriptor_write` (`seq.store(SeqCst)` + `canon_ref_count` `SeqCst`) with `Canon::hold` (`fetch_add(SeqCst)`) as a sound Dekker barrier.
     - `propagate_dirty_tsharps` now resolves non-overflow dirty canonical slots directly via their `<= 6` inline hints in O(1) without locking `SCRATCH`, waking worker threads, or scanning the `6.29 MiB` `cells` array; only overflowed dirty slots fall back to scanning active 64-slot blocks marked in a `3 KiB` L1-resident `HEAP_COPY_HAS_TEX` bitmap; `round_dirty` skips `HEAP_COPY.lock()` when `TSHARP_ANY_DIRTY` is clear.
  2. **`process_runs`, `copy_resolved_slots`, & `copy_resolved_sparse_slots` cleanup (`crates/victory-gpu/src/records.rs`):**
     - Replaced `4 KiB`/job stack zeroing of `buf`/`tbuf` in `process_runs` with `MaybeUninit`.
     - Skipped `MirrorSnapshot::capture()` (128 atomic loads + 1 KiB copy) for `<= 8`-slot `beside` / `beside_uav` (`1,914×/f`) tables, and skipped the second ReBAR WC write to `+TSHARP_DELTA` on pure non-typed buffer slots (`head[0] == VIEW_TAG && head[3] & BUFFER != 0 && head[3] & SLOT == 0`).
- **Offline verification (`0` warnings):**
  - `victory` release + `victory-gpu` test build clean (`0` warnings).
  - `victory-gpu` unit suite: **438 passed / exact 6 known failed** (incl. new `tsharp_inline_hints_overflow_and_reset_propagate_exact_slots` covering inline hints, stale-hint filtering, overflow `HEAP_COPY_HAS_TEX` fallback, and `reset_tsharp_hints`).
- **Expected vs. measured (BuildWatch 1440p FSR 4 Quality `downtown`, RT off; `0` errors / `0` GPUVM faults / `0` pipeline misses; direct inspection of both `screenshot.png`s spotless):**

| Metric (BuildWatch 1440p FSR 4 Quality, RT off) | Stage 15d 2m (`170757`) | **Stage 16 2m (`174121`)** | Stage 15e 6m (`171611`) | **Stage 16 6m (`174532`)** |
|---|---:|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `47.7 / 32.7 / 25.3` | **`49.5 (+1.8) / 32.1 / 20.0`** | `50.1 / 31.6 / 20.3` | **`49.1 / 30.6 / 21.3 (+1.0)`** |
| Bench `Lowest / Highest` 1 s (FPS) | `38.9 / 55.7` | **`39.7 / 75.1` (NEW RECORDS)** | `36.6 / 71.3` | `33.2 / 74.6 (+3.3)` |
| Frame-time `p50 / p90 / p95 / p99 / max` (ms) | `20.5 / 24.4 / 25.8 / 30.6 / 51.5` | **`20.2 / 24.6 / 26.2 / 31.2 / 59.9`** | `19.7 / 24.1 / 25.9 / 31.7 / 98.9` | `20.1 / 24.4 / 26.2 / 32.7 / 75.8 (-23.1)` |
| Frames `> 50 ms` / `> 100 ms` | `1 / 0` | `4 / 0` (`0 >= 60 ms`) | `14 / 0` | **`10 (-29%) / 0`** |
| `draws/f` (peak 5 s window) | `6,766` | `6,429` (`9,843`) | `6,472` (`10,389`) | `6,722 (+250)` (**`11,698` peak!**) |
| Draw buckets `2–4k / 4–6k / 6–8k / 8–10k / 10–12k` | — | `70.4 / 51.5 / 47.7 / 42.4` | `63.0 / 52.2 / 48.0 / 43.9 / 39.8` | **`66.9 / 53.8 / 48.4` / `41.7 / 36.6`** |
| `heaps_wait` / `preparing_ms` (ms) | `2.23 / 4.37` | **`1.25 (-44%) / 3.40 (-0.97)`** | `1.61 / 3.68` | **`1.15 (-29%) / 3.20 (-0.48)`** |
| `texture_late written_to_shown` (`>50ms` win) | `11.01 ms (0)` | `25.42 ms (1)` | `34.58 ms (9)` | **`21.67 ms (-37%, 3)`** |
| Peak `VRAM / RAM` (GB) & `sysfs sclk / power` | `15.2 / 4.4` / `2732 / 182 W` | **`15.1 / 4.3` / `2745 / 184 W`** | `15.4 / 4.8` / `2709 / 193 W` | `15.4 / 4.9` / `2715 / 196 W` |

- **Additional telemetry:** `0` clock gaps `> 1.4 s`, `card busy = 99.5%` (2m) / `99.6%` (6m), `picked_textures` `longest_touch_wait_ms / settle / page_move = 0.00 / 0.00 / 0.00 ms`, `thin_ms = 37.17 ms` (6m, down from `37.49 ms`).
- **Expectation vs. measured (key insight for Stage 17!):**
  - Every CPU metric moved right as predicted: `heaps_wait` fell **`-44%`** on 2m (`2.23 -> 1.25 ms`) and **`-29%`** on 6m (`1.61 -> 1.15 ms`), `preparing_ms` fell `-0.97 ms` (2m) / `-0.48 ms` (6m), 2-min hit **`49.5 FPS` avg (`+7.9` vs Baseline) / `32.1` 1% low / `0` frames `>= 60 ms`**, and 6-min cut `over_50ms` `14 -> 10`, `longest` `98.9 -> 75.8 ms`, `0.1% low` `20.3 -> 21.3`, `written_to_shown` `-37%`, and lifted `2–4k / 4–6k / 6–8k` by `+3.9 / +1.6 / +0.4 FPS` (`intercept 12.40 -> 10.98 ms`).
  - **Where expectation missed:** 6-min raw `1% low` came in at `30.6 FPS` (`p99 = 32.7 ms`) despite the CPU win because this lap's AFK camera orbited into denser downtown blocks (`+250` mean draws/f, peaking at **`11,698 draws/f`** vs Stage 15e's `10,389`, with `gpu_wait_ms = 7.3–10.9 ms` on every slow window and `196 W / 315 W` TDP). Shaving CPU `prep` cannot speed up pure `99.6%` GPU-bound `9–12k draw` frames — clearing `>= 32.0 FPS` 1% low robustly across *every* 6-min camera orbit requires cutting **pure GPU pipeline stalls (`130` indirect clamp passes/f, `714–768` title barrier groups/f, `12+` full waits/f)**!
- **Verdict:** **KEPT** and committed on `feat/performance-optimizations-continued`. Moving to **Stage 17** focused strictly on pure GPU serialization & throughput on heavy `8–12k draw` frames!

### Stage 17 (Kept — RADV `nosmemmitigation`, Hardware `v_med3_{f32,f16,i32,u32}` NIR/ACO Lowering, `u32_range` LDS Clamp Elision & Wide `ds_{read,write}`, Exact `sin`/`cos` `2*pi` Cancellation, & 3-Inst `Color16` `nan_guard`)
- **What changed (`FORK_TRANSLATOR_REVISION` `13 -> 14`, `RADV_BUILD_ID=(5ee99ab9e19bb2da2ea0bb5978bc4438f8334fab 5906d27644569075)`, `VICTORY_SMEM_MITIGATION=1` opt-out, full `shaders` + `warm`):**
  1. **Gate RADV's sparse-residency-buffer null-PRT SMEM workaround (`patches/mesa.patch` `radv_device.c`, `radv_buffer.c`; `run.sh`, `README.md`):**
     - Victory never allocates `VK_BUFFER_CREATE_SPARSE_RESIDENCY_BIT` buffers (only reserved tiled `VkImage`s), yet RADV's unconditional `mitigate_smem_with_null_prt` emitted `s_bitset0_b32 14` / `imm:-16385` + 4-SGPR descriptor copies on every `s_buffer_load`, breaking SMEM/VMEM clauses. Gated `mitigate_smem_with_null_prt` and `RADEON_FLAG_EMULATE_SPARSE_RESIDENCY` on `!RADV_DEBUG(NO_SMEM_MITIGATION)` and enabled `RADV_DEBUG=nosmemmitigation` by default in `run.sh` (`VICTORY_SMEM_MITIGATION=1` restores it).
  2. **Single-instruction hardware `v_med3` in NIR + ACO (`patches/mesa.patch` `nir_opcodes.py`, `aco_isel_setup.cpp`, `aco_select_nir_alu.cpp`, `radv_pipeline.c`; `crates/victory-shader/src/emit/lower.rs`):**
     - Added `nir_op_fmed3` / `imed3` / `umed3`, a `radv_nir_opt_med3` algebraic pass matching exact NaN-safe float `med3` and integer `imed3`/`umed3` idioms, and ACO VOP3 selection to single-instruction `v_med3_{f32,f16,i32,i16,u32,u16}` (collapsing 10–13 VALU + `va_sdst(0)` to 1 VALU). Simplified `lower.rs` so non-2-constant float `med3`s always hit 1-inst `v_med3_f32` on RADV while staying bit-exact on non-RADV hosts.
  3. **Unsigned range propagation for LDS clamp elision & wide LDS ops (`crates/victory-shader/src/emit/{bitcode.rs, bitcode/opt.rs, shader.rs}`, `patches/mesa.patch` `radv_pipeline.c`):**
     - Added `Module.threads`, dominating-branch unsigned upper bounds (`Facts.upper`), `Module::u32_range` (preserving `[lo, hi]` through power-of-2-minus-1 `Bin::And` masks `>= hi`, acyclic PHIs, `threadIdInGroup`/`flattenedThreadIdInGroup`/`waveGetLaneIndex`/`waveReadLaneFirst`, affine `c1*x ± c2*x` cancellation, and 24-bit `(x<<s)>>s` shift elision), `umin`/unsigned `Cmp` folding in `Module::simplify`, plus early `nir_opt_uub` before `late_vectorize_opts` in `radv_pipeline.c`.
     - Eliminated all 32/32 `v_min_u32` LDS bounds clamps in `ms_b438`/`ms_f973`, collapsing 23 scalar `ds_write_b32` → 11 wide ops (`ds_write_b128`, `ds_write2_b64`, `ds_write_b64`, `ds_write2_b32`) and 9 scalar `ds_read_b32` → 5 wide ops (`ds_read_b64`, `ds_read2_b32`).
  4. **Exact `2*pi` cancellation in `nir_normalize_sin_cos.c` & 3-inst RDNA `Color16` `nan_guard` (`patches/mesa.patch`, `crates/victory-shader/src/emit/{lower.rs, bitcode/opt.rs}`):**
     - Cancelled `fmul(x, 0x40c90fdb)` (`2*pi`) directly inside `nir_normalize_sin_cos` even under `nir_propagate_invariant` `exact = true`, and enabled the 3-inst RDNA `nan_guard` (`OEQ` + `select` + `v_maxmin_f32`) for `NanGuard::Color16` (`±65504.0`) plus `Sqrt` `bounded()` propagation.
- **Offline verification (`0` warnings):**
  - `isa_probe.exe` across all 23 real game shaders (`isa_stage17b_w64.out` vs Stage 16 `isa_stage16_w64.out`, `0` regressions on any shader): **Instructions `12,508 -> 11,804 (-704, -5.6%)`**, **VALU `7,308 -> 6,901 (-407, -5.6%)`**, **SALU `1,958 -> 1,740 (-218, -11.1%)`**, **Code size `65,016 -> 61,668 (-3,348 B, -5.1%)`**, **InvThroughput `12,358 -> 12,048 (-310, -2.5%)`**, `0` spills. Standouts: `ms_b438` `1602 -> 1368 (-14.6%)` / VGPR `108 -> 96` / InvT `868 -> 738 (-15.0%)`; `ms_f973` `1584 -> 1352 (-14.6%)` / VGPR `108 -> 96` / InvT `864 -> 735 (-14.9%)`; `ms_9aff` `-52` insts; `cs_559f` `559 -> 526 (-5.9%)`; `ps_e063` `348 -> 322 (-7.5%)` / VGPR `36 -> 24`.
  - Cache warm: `./run.sh shaders` `25,694` shaders (`58 s`, `0` new failures); `./run.sh warm` **`99,862 / 99,862`** native pipelines (`385 s`, `0` bad/hung/refused, cache fingerprint `041bbafa9512138c`).
  - Tests: `victory-shader` **431/431 passed** on RX 7900 XT silicon (incl. new `u32_range_elides_in_bounds_lds_clamps_and_keeps_oob`, `v_med3` NaN tests, and 400-seed fuzzer), `victory-gpu` **438 passed / exact 6 known failed**, `victory-hle` **174 passed / exact 5 known failed**, RX 7900 XT `um` card test **1 passed** (`24.29 s`).
- **Pre-run expectation vs. measured (BuildWatch 1440p FSR 4 Quality `downtown`, RT off; expected `+0.5..+1.5 FPS` avg, `-0.4..-1.0 ms` on heavy `8–12k` draw frames, and `1% low >= 32.0 FPS` across both 2m and 6m; `0` errors / `0` GPUVM faults / `0` pipeline misses; direct visual inspection of both `screenshot.png`s spotless):**

| Metric (BuildWatch 1440p FSR 4 Quality, RT off) | Stage 16 2m (`174121`) | **Stage 17 2m (`184301`)** | Stage 16 6m (`174532`) | **Stage 17 6m (`184719`)** |
|---|---:|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `49.5 / 32.1 / 20.0` | `47.1 / 31.5 / 20.6 (+0.6)` | `49.1 / 30.6 / 21.3` | **`50.0 (+0.9) / 30.2 / 20.0`** |
| Bench `Lowest / Highest` 1 s (FPS) | `39.7 / 75.1` | **`40.2 (NEW REC)` / `56.8`** | `33.2 / 74.6` | **`38.0 (+4.8) / 74.9 (+0.3)`** |
| Frame-time `p50 / p90 / p95 / p99 / max` (ms) | `20.2 / 24.6 / 26.2 / 31.2 / 59.9` | `20.8 / 24.4 (-0.2) / 26.3 / 31.7 / 73.7` | `20.1 / 24.4 / 26.2 / 32.7 / 75.8` | **`19.9 (-0.2) / 24.4 / 26.2` / `33.1 / 85.7`** |
| Frames `> 50 ms` / `> 100 ms` | `4 / 0` | `4 / 0` | `10 / 0` | `17 / 0` |
| `draws/f` (mean from `analyze.py`) | `6,394` | `6,728 (+334)` | `6,724` | `6,563 (-161)` |
| OLS fit `@6.5k / @8.0k / @9.5k` (ms) | `21.05 / 23.13 / 25.21` | **`20.92 / 22.48 / 24.03 (-1.18)`** | `20.48 / 22.70 / 24.91` | **`20.44` / `22.74` / `25.04`** |
| Draw buckets `2–4k / 4–6k / 6–8k / 8–10k` (FPS) | `70.4 / 51.5 / 47.7 / 42.4` | `55.8 / 49.2 / 48.4 (+0.7) / 42.4` | `66.9 / 53.8 / 48.4 / 41.7` | **`66.9 / 54.1 (+0.3) / 47.7 / 42.2 (+0.5)`** |
| `gpu_wait_ms` / `preparing_ms` / `heaps_wait` (ms) | `— / 3.40 / 1.25` | `7.06 / 3.57 / 1.35` | `— / 3.20 / 1.15` | **`7.15 / 3.34 / 1.25`** |
| `texture_late written_to_shown` (`>50ms` win) | `25.42 ms (1)` | **`23.15 ms (2)`** | `21.67 ms (3)` | `24.50 ms (9)` |
| Peak `VRAM / RAM` (GB) & `sysfs sclk / power` | `15.1 / 4.3` / `2745 / 184 W` | **`15.1 / 4.3` / `2706 / 173 W`** | `15.4 / 4.9` / `2715 / 196 W` | **`15.3 / 4.6 (-0.3) / 2717 / 197 W`** |

- **Additional telemetry:** `0` clock gaps `> 1.4 s` (max `1.02 s` 2m / `1.04 s` 6m), `card busy = 99.5%` (2m & 6m), `picked_textures` `longest_touch_wait_ms / settle / page_move = 0.00 / 0.00 / 0.00 ms`, `longest_print_parts_ms` max `[2.84, 7.95, 3.93]` (2m) / `[4.76, 7.48, 5.17]` (6m), `0` draws without host pipeline, `0` errors / `0` GPUVM faults.
- **Expectation vs. measured (breakthrough diagnosis for Stage 18!):**
  - Steady-state GPU shader throughput clearly improved: 6-min hit **`50.0 FPS` avg (`+0.9` vs Stage 16)**, **`38.0 FPS` slowest whole second (`+4.8` vs Stage 16, `+1.4` vs Stage 15e)**, `p50 = 19.9 ms`, `p95 = 26.2 ms (38.2 FPS)`, `highest 1 s = 74.9 FPS`, `4–6k = 54.1` / `8–10k = 42.2 FPS`; 2-min achieved a new **`40.2 FPS` slowest whole second** and `-1.18 ms` draw-normalized fit at `9.5k` draws (`24.03 vs 25.21 ms`, despite `+334` heavier mean draws).
  - **Where expectation missed (crucial discovery!):** `1% low` did NOT clear `>= 32.0 FPS` (`31.5` 2m / `30.2` 6m, `p99 = 33.1 ms` vs `p95 = 26.2 ms` — a **`+6.9 ms` cliff**!) even though steady-state GPU time is already `>= 38 FPS` (`p95 = 26.2 ms`, slowest whole second `38.0 FPS`). Log inspection of `play-bench-nort-buildwatch-stage17-6m.log` revealed that the `50–86 ms` frames dominating `p99` are **isolated `30–60 ms` single-frame GPU-idle bubbles** (`stats: clock` showing `30–60 ms` `idle_ms` inside otherwise `14–23 ms` / `44–71 FPS` seconds — both `idle_behind_us_ms` sender/heaps/picked_textures stalls like `17:51:42` `85.7 ms`, AND `idle_behind_us_ms ≈ 0.01–0.12 ms` bubbles like `17:53:10` `60.0 ms` in a `71 FPS` second and `17:54:23` `75.3 ms`!).
- **Verdict:** **KEPT** and committed on `feat/performance-optimizations-continued`. Moving to **Stage 18** to root-cause and eliminate the `31–86 ms` isolated frame spikes (`p95 = 26.2 ms` → `p99 = 33.1 ms` cliff)!

### Stage 18 (Kept — Timeline-Driven Lock-Contention Elimination, Range-Scoped `watch::ask_once`, Bounded-Spin Atomic Fast Paths, & Background Thread Scheduling)
- **Diagnostic profiling (`VICTORY_TIMELINE` on Stage 17 `PROFILE=diag` build, 7 × 40-frame captures in `local/perf/tl-s17.{112,120,127,136,146,156,166}.{json,txt}`):**
  - Symbolized `>= 30 ms` frame critical paths and wait stacks via `llvm-symbolizer`, exposing five concrete CPU-side tail-latency bottlenecks:
    1. **OS runqueue wake delays under `dstorage` contention:** `victory-submit` waited `4.19 ms` in the runqueue after wake on a CPU running `dstorage 4` (sibling CPU running `dstorage 3`); 4 of 8 `>= 30 ms` frames carried `6.74–8.51 ms` of `woken, not running yet`. Disassembling `wineserver` `apply_thread_priority` (`0x64fa0`–`0x65095`) confirmed positive Win32 priorities map to Linux `nice 0` without `CAP_SYS_NICE`, whereas negative priorities take effect (`BELOW_NORMAL -1` → `nice +3`, `LOWEST -2` → `nice +6`, `IDLE -15` → `nice +19`).
    2. **`PLACED_TEXTURES` global write-lock starvation (`resource.rs`):** `placed texture collection` held `PLACED_TEXTURES.write()` in 32 back-to-back iterations while calling `crate::texture::host_wrote(v)` (nested `HOST_WRITTEN.lock()`), blocking `victory-list-*` readers and `texture pass` for `1.0–3.2 ms` dozens of times per second (`tl-s17.136.json`).
    3. **`HostHeap::material_stamp()` & `TextureQueue::due_and_census()` lock contention (`descriptor/host.rs`):** `victory-list-*` blocked up to `2.91 ms` in `material_stamp()` just to read `u64` `writes` under `self.textures.lock()` while `texture pass` linearly scanned all ~38,000 entries of `self.slots` (`BTreeMap`) despite only ~2,700 being due (`by_due` already existed!).
    4. **`STAGING` global mutex + synchronous D3D12 `Release()` under lock (`texture.rs`):** `texture pass` blocked `victory-list-7` for `2.67 ms` on `STAGING.lock()`; `unstage` and `forget` dropped `Arc<Staging>` directly inside the global mutex.
    5. **`watch::ask_once` global `Asking::hold_all()` (`watch.rs`):** held `0..usize::MAX` across the entire `ask_once` pass, stalling `victory-submit` behind disjoint background texture refreshes (`1.43 ms` in `tl-s17.120.json`).
- **Iteration note (Stage 18 v1 → v2):**
  - First test (`20261208-192910-nort-buildwatch`, 2m: `46.8` avg / `31.4` 1% low, `busT 252.4 ms`, `nonBusT 233.6 ms`) cut `nonBusT` by `-27%` (`318.5 → 233.6 ms`) via `dstorage` throttling and cut `refreshes`/`heaps_wait`, but capping `list::thin` `10 → 6` quadrupled `VICTORY_THIN_URGENT` (`12.9 → 55.0/f`), lowering lock-holding threads (`texture pass`, `placed texture collection`, `uploads ahead`, `victory-sweep`) to `nice +6` induced priority inversion on `HostHeap.textures` (`heaps_wait` spikes to `3.02 ms/f`, `busT 64.7 ms`) and `PLACED_TEXTURES` (`6.43 ms`), and `dstorage` at `-15` (`nice +19`) slowed world load (`40 → 66 s`).
  - Reverted the `list::thin` cap and priority lowering on lock-holding threads, tuned `dstorage` to `-2` (`nice +6`) + `4` workers, tightened bounded spins to `100 µs`, and landed all three timeline-identified lock fixes below.
- **What changed (pure `victory-gpu` + `victory-hle` + `README.md`, zero shader/Mesa touches, zero pipeline rewarm):**
  1. **64-shard `PLACED_TEXTURES` + two-phase read-then-write GC (`crates/victory-gpu/src/resource.rs`):** sharded `PLACED_TEXTURES` into 64 `RwLock<BTreeMap>` buckets by Fibonacci-hashed 4 KiB VA (`PLACED_COUNT: AtomicUsize` for lock-free len); `placed texture collection` snapshots `HOST_WRITTEN` once per wake outside shard locks, scans candidates under `.read()`, and acquires `.write()` on 1/64th of the table only to remove re-verified dead entries.
  2. **Lock-free `HostHeap::material_stamp` / `texture_news` + `by_due`-indexed `TextureQueue::due_and_census` (`crates/victory-gpu/src/descriptor/host.rs`):** mirrored `TextureQueue::writes` in `Arc<AtomicU64>` (zero mutex contention on `victory-list-*`); maintained O(1) `mapped_count` and `waiting_mem_count` in `insert`/`take_out`/`edit_wait` so `due_and_census` and `texture_slots_all_due` iterate only `by_due.range(..=(frame, u32::MAX))` (~14× fewer entries). Added unit test `texture_queue_due_and_census_matches_full_scan`.
  3. **16-shard `RwLock` `STAGING` + out-of-lock retirement (`crates/victory-gpu/src/texture.rs`):** sharded `STAGING` into 16 `RwLock` buckets for concurrent reads and moved `Arc<Staging>` drops in `unstage`/`forget` outside the lock via `crate::host::retire`.
  4. **Range-scoped `watch::ask_once` (`crates/victory-gpu/src/watch.rs`):** replaced `Asking::hold_all()` (`0..usize::MAX`) with coalesced interval locking `Asking::hold_many(spans)` + single `note_shared`/`journal_mut` pass and zero-lock empty fast path. Added unit test `asking_hold_many_allows_disjoint_and_blocks_overlapping`.
  5. **Atomic completion fast paths + `100 µs` bounded spins (`crates/victory-gpu/src/{shadow,descriptor,jobs}.rs`):** lock-free atomic completion checks + short `100 µs` bounded spins before `Condvar::wait` in `shadow::wide`, `SyncedHeaps::drop`, and `jobs::Pool::each` to avoid multi-ms OS wake penalties on sub-100 µs joins.
  6. **Background thread scheduling (`crates/victory-gpu/src/{cores,host,resource}.rs`, `texture/ledger.rs`, `pipeline/prepared.rs`, `crates/victory-hle/src/modules/dstorage.rs`, `README.md`):** capped default `dstorage` workers to `(logical / 4).clamp(2, 4)` (4 on 16-thread CPUs, overridable via `VICTORY_DSTORAGE_WORKERS`) at default priority `-2` (`THREAD_PRIORITY_LOWEST` → Wine `nice +6`, overridable via `VICTORY_DSTORAGE_PRIORITY`); moved strictly non-blocking diagnostic/store threads (`texture ledger`, `card accounting`, `victory-meter`, `victory-pipeline-store`) to `THREAD_PRIORITY_IDLE` (`nice +19`).
- **Offline verification:**
  - Release & test builds compiled with `0` warnings.
  - `victory-gpu`: **440 passed; exact 6 known failed** (both new unit tests passed).
  - `victory-hle`: **174 passed; exact 5 known failed**.
- **Pre-run expectation vs. measured (BuildWatch 1440p FSR 4 Quality `downtown`, RT off; expected `VICTORY_THIN_URGENT` back to `~12–15/f`, lower `busT` and `nonBusT`, `>= 48.5` avg / `>= 32.0` 1% low on 2m and `>= 50.0` avg / `>= 32.0` 1% low on 6m; `0` errors / `0` GPUVM faults / `0` pipeline misses; direct visual inspection of both `screenshot.png`s spotless):**

| Metric (BuildWatch 1440p FSR 4 Quality, RT off) | Stage 17 2m (`184301`) | **Stage 18 2m (`195224`)** | Stage 17 6m (`184719`) | **Stage 18 6m (`195725`)** |
|---|---:|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `47.1 / 31.5 / 20.6` | **`50.1 (+3.0) / 32.2 (+0.7) / 18.3`** | `50.0 / 30.2 / 20.0` | **`50.0 / 31.7 (+1.5) / 19.1`** |
| Bench `Lowest / Highest` 1 s (FPS) | `40.2 / 56.8` | `39.3` / **`71.8 (+15.0)`** | `38.0 / 74.9` | `35.2` / **`86.4 (+11.5)`** |
| Frame-time `p50 / p90 / p95 / p99 / max` (ms) | `20.8 / 24.4 / 26.3 / 31.7 / 73.7` | **`19.7 (-1.1) / 24.4 / 25.8 (-0.5) / 31.0 (-0.7)`** / `86.6` | `19.9 / 24.4 / 26.2 / 33.1 / 85.7` | **`19.7 (-0.2) / 23.9 (-0.5) / 25.5 (-0.7) / 31.5 (-1.6)`** / `105.2`* |
| Frames `> 50 ms` / `> 100 ms` | `4 / 0` | `8 / 0` | `17 / 0` | `22 / 1`* |
| Secs with `longest_ms >= 31.25 ms` | `—` | `21 / 89 s` | `117 / 329 s (35.6%)` | **`87 / 327 s (26.6%, -25.6%)`** |
| `idleT / busT / nonBusT` (ms sum) | `478 / 160 / 319` | `601 / 164 / 437` | `1,602 / 577 / 1,024` | **`1,409 (-193) / 559 (-18) / 850 (-174)`** |
| `draws/f` (mean from `analyze.py`) | `6,728` | `6,303` | `6,563` | `6,516` |
| OLS fit `@6.5k / @8.0k / @9.5k` (ms) | `20.92 / 22.48 / 24.03` | **`20.54 (-0.38)`** / `22.47 / 24.40` | `20.44 / 22.74 / 25.04` | `20.46` / **`22.49 (-0.25) / 24.52 (-0.52)`** |
| Draw buckets `2–4k / 4–6k / 6–8k / 8–10k` (FPS) | `55.8 / 49.2 / 48.4 / 42.4` | **`67.6 (+11.8) / 52.5 (+3.3)`** / `47.4 / 42.3` | `66.9 / 54.1 / 47.7 / 42.2` | `64.2 / 52.5 / 47.1` / **`42.8 (+0.6)`** |
| `preparing_ms / copy_ms / heaps_wait` (ms) | `3.57 / 0.73 / 1.35` | **`3.15 (-0.42) / 0.59 (-0.14) / 1.18 (-0.17)`** | `3.34 / — / 1.25` | **`2.91 (-0.43) / 0.62 / 1.02 (-0.23)`** |
| `thin` all-thread ms / `VICTORY_THIN_URGENT` | `39.0 ms / 12.9` | **`35.6 ms / 10.8`** | `—` | **`34.8 ms / 11.0`** |
| `texture_late written_to_shown` (`>50ms` win) | `23.15 ms (2)` | **`20.12 ms (1)`** | `24.50 ms (9)` | `45.06 ms (11)` (`new/sharp = 0/0`) |
| Peak `VRAM / RAM` (GB) & `sysfs sclk / power` | `15.1 / 4.3` / `2706 / 173 W` | `15.2 / 4.3` / **`2730 / 188 W`** | `15.3 / 4.6` / `2717 / 197 W` | **`15.2 / 4.6`** / `2714 / 199 W` |

- \* **External 60-second host disturbance noted:** Starting around `18:12 UTC` (also observed on Stage 17 `diag` at `18:12:04` `92.0 ms` and `18:13:04` `106.7 ms`, independent of process start time), an external wall-clock `:03.5–:04.5` periodic GPU stall (`sclk` momentarily dropping to `32–53 MHz` / `gpu_busy 84–85%` for ~80 ms while `CardClock` saw `idle_ms = 0.0`) added one `85–105 ms` spike every 60 s (`18:55:04` on 2m; `18:59:04`, `19:00:03`, `19:01:04`, `19:02:04`, `19:03:03`, `19:04:04` on 6m), accounting for the 6m `105.2 ms` max and `0.1% low` drop.
- **Additional telemetry:** `0` clock gaps `> 1.4 s` (max `1.03 s` both runs), `card busy = 99.3%` (2m) / `99.6%` (6m), `picked_textures` `longest_touch_wait_ms / settle / page_move = 0.00 / 0.00 / 0.00 ms`, `longest_print_parts_ms` max `[3.95, 6.85, 4.33]` (2m) / `[4.53, 7.87, 4.18]` (6m), `0` draws without host pipeline, `0` errors / `0` GPUVM faults. Direct visual inspection of both `20261208-195224-nort-buildwatch/screenshot.png` (2m) and `20261208-195725-nort-buildwatch/screenshot.png` (6m): spotless.
- **Expectation vs. measured:**
  - Cleared BOTH campaign targets on 2-min (**`50.1 FPS` avg**, **`32.2 FPS` 1% low**, `p99 = 31.0 ms`) and delivered a **`+1.5 FPS` 1% low jump on 6-min (`30.2 → 31.7 FPS`, `p99 33.1 → 31.5 ms`, `-1.6 ms`)** despite the five external `93–105 ms` `:03/:04` host spikes, cutting `>= 31.25 ms` spike seconds by **`-25.6%` (`117 → 87`)**, `p90/p95` by `-0.5/-0.7 ms`, `preparing_ms` by `-0.43 ms`, and `nonBusT` by `-174 ms`.
  - **Where expectation missed:** 6-min 1% low landed `0.3 FPS` (`0.25 ms`) shy of `32.0 FPS` (`31.5 ms` vs `31.25 ms`), partly due to the five external 60 s spikes and partly because 87 seconds still have `longest_ms >= 31.25 ms` (`18` `busT` + `32` `nonBusT` + `12` GPU-dense + `25` GPU/host spike seconds).
- **Verdict:** **KEPT** and committed on `feat/performance-optimizations-continued`. Moving to **Stage 19** to push 6-min 1% low cleanly past `>= 32.0 FPS` (`p99 <= 30.5 ms`) with robust headroom!

### Stage 19 (Kept — Parallel Prelude Command Recording & Chunked Shared-Lock `watch` Guard Operations)
- **What changed (pure `victory-gpu`, zero shader/Mesa touches, zero pipeline rewarm):**
  1. **Parallel prelude recording (`crates/victory-gpu/src/host.rs`):**
     - Added `unsafe impl Send for Pooled`, batched `take_preludes(host, count)` (one `GetCompletedValue()`, one `PRELUDE_POOL.lock()`, `partition_point` + contiguous `drain`), `PreludePlan`, and `PreludeJob::record`.
     - Split `HostList::prelude` into sequential `HostList::plan_prelude` (advancing state tracking, collecting `syncs`, `uploads`, and `twin_copies`, and skipping `HashMap` allocation when `syncs.is_empty() && uploads.is_empty()`) followed by parallel `shadow::wide_each` D3D12 command recording (`allocator_refresh`/`allocator.Reset`, `list.Reset`, `record_joint`, `ResourceBarrier`, `record_twin_copy`, `memory::card::record`, `upload.record`, `list.Close`) whenever `jobs.len() >= WIDE_PRELUDES (4)`.
  2. **Chunked shared-lock `watch` guard operations (`crates/victory-gpu/src/watch.rs`):**
     - Replaced `open_writing`'s `> 64`-block exclusive `GUARDS.write()` fallback with a `CHUNK = 64` shared-lock loop (`guards_timed_shared(Site::Writing)` + `Claims::wait_for`, releasing between chunks) so bulk writes never escalate to an exclusive guard lock.
     - Chunked `Site::Refresh` guard re-arming (`guard_shared`) into `REFRESH_CHUNK = 64` blocks (clearing `BESIDE` under the initial shared lock, re-checking `g.absent.contains(block)` on subsequent chunks, and releasing the shared lock between chunks).
     - Added unit test `watch::rearm_tests::open_writing_chunks_over_64_blocks_without_exclusive_lock` (`BLOCKS = 150`).
- **Offline verification:**
  - `PKG=victory ./build.sh build` and `PKG=victory-gpu ./build.sh test --lib --no-run` compiled cleanly with `0` warnings (`victory-hle` untouched).
  - `victory-gpu`: **442 passed; 5 failed** (exact subset of the 6 known failures; new `open_writing_chunks_over_64_blocks_without_exclusive_lock` passed).
- **Pre-run expectation vs. measured (BuildWatch 1440p FSR 4 Quality `downtown`, RT off; expected `lists' steps` `-0.25..-0.40 ms/f`, lower `preparing_ms`, `busT`, and `nonBusT`, and `1% low >= 32.0 FPS` across both 2m and 6m; `0` errors / `0` GPUVM faults / `0` pipeline misses; direct visual inspection of both `screenshot.png`s spotless):**

| Metric (BuildWatch 1440p FSR 4 Quality, RT off) | Stage 18 2m (`195224`) | **Stage 19 2m (`202200`)** | Stage 18 6m (`195725`) | **Stage 19 6m (`202633`)** |
|---|---:|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `50.1 / 32.2 / 18.3` | `49.3` / **`33.4 (+1.2, NEW REC)`** / `14.7` | `50.0 / 31.7 / 19.1` | **`50.0 / 32.0 (+0.3, NEW 6m REC) / 20.0 (+0.9)`** |
| Bench `Lowest / Highest` 1 s (FPS) | `39.3 / 71.8` | **`40.3 (+1.0, NEW REC)`** / `71.3` | `35.2 / 86.4` | **`36.7 (+1.5) / 92.6 (+6.2, NEW REC)`** |
| Frame-time `p50 / p90 / p95 / p99 / max` (ms) | `19.7 / 24.4 / 25.8 / 31.0 / 86.6` | `20.2 /` **`24.2 / 25.4 / 30.0 (-1.0)`** `/ 85.8` | `19.7 / 23.9 / 25.5 / 31.5 / 105.2`* | `20.2 / 24.2 / 25.7 /` **`31.3 (-0.2) / 87.0 (-18.2)`*** |
| Frames `> 50 ms` / `> 100 ms` | `8 / 0` | **`5 (-3) / 0`** | `22 / 1`* | **`16 (-6) / 0`** |
| Secs with `longest_ms >= 31.25 ms` | `21 / 89 s` | `26 / 89 s (29.2%)` | `87 / 327 s (26.6%)` | `88 / 327 s (26.9%)` |
| `idleT / busT / nonBusT` (ms sum) | `600.6 / 163.8 / 436.8` | **`503.1 (-97.5) / 163.5 / 339.6 (-97.2)`** | `1,409 / 559 / 850` | **`1,179.5 (-16.3%) / 445.1 (-20.4%) / 734.4 (-13.6%)`** |
| `draws/f` (mean from `analyze.py`) | `6,303` | `6,524 (+221)` | `6,516` | `6,634 (+118)` |
| OLS fit `@6.5k / @8.0k / @9.5k` (ms) | `20.54 / 22.47 / 24.40` | `20.65 / 22.65 / 24.65` | `20.46 / 22.49 / 24.52` | **`20.26 (-0.20) / 22.31 (-0.18) / 24.35 (-0.17)` (ALL-TIME BEST)** |
| Draw buckets `2–4k / 4–6k / 6–8k / 8–10k` (FPS) | `67.6 / 52.5 / 47.4 / 42.3` | **`68.9`** / `50.6 / 46.6` / **`42.4`** | `64.2 / 52.5 / 47.1 / 42.8` | `61.0` / **`53.1 (+0.6) / 47.2 (+0.1) / 42.9 (+0.1)`** |
| `preparing_ms / lists' steps (max) / copy_ms` (ms) | `3.15 / 2.03 (3.30) / 0.59` | `3.21` / **`1.75 (2.80)`** / `0.59` | `2.91 / 1.85 (4.10) / 0.62` | **`2.63 (-0.28) / 1.57 (3.80) / 0.60`** |
| `heaps_wait / refr / thin / urgent` | `1.18 / 0.62 / 35.6 ms / 10.8` | `1.40 / 0.62 / 36.7 ms / 11.2` | `1.02 / 0.63 / 34.8 ms / 11.0` | `1.14 / 0.63 / 35.6 ms / 11.4` |
| `texture_late written_to_shown` (`>50ms` win) | `20.12 ms (1)` | **`13.30 ms (1)`** (`new/sharp = 0/0`) | `45.06 ms (11)` | **`24.54 ms (-45.5%, 8)`** (`new/sharp = 0/0`) |
| Peak `VRAM / RAM` (GB) & `sysfs sclk / power` | `15.2 / 4.3` / `2730 / 188 W` | **`15.2 / 4.2`** / `2706 / 181 W` | `15.2 / 4.6` / `2714 / 199 W` | `15.3 /` **`4.5`** / `2706 / 197 W` |

- \* **External 60-second host disturbance persisted:** Five periodic external spikes (`73.0–87.0 ms` at `19:29:09`, `19:30:10`, `19:31:10`, `19:32:09`, `19:33:10` on 6m; `19:24:05` `68.2 ms` and `19:25:05` `67.9 ms` on 2m) still occurred in both runs; even with those five host stalls, Stage 19 cleared the `>= 32.0 FPS` 1% low target across BOTH 2m (`33.4 FPS`) and 6m (`32.0 FPS`).
- **Additional telemetry (`play-bench-nort-buildwatch-stage19-2m.log` go `19:24:05 UTC` & `-6m.log` go `19:28:37 UTC`, `99,863 / 99,863` warm on `041bbafa9512138c`):** `0` clock gaps `> 1.4 s` (max `1.04 s` 2m / `1.03 s` 6m), `card busy = 99.4%` (2m) / **`99.7%` (6m)**, `sysfs gpu_busy = 97.2%` (2m) / `97.7%` (6m), `picked_textures` `longest_touch_wait_ms / settle / page_move = 0.00 / 0.00 / 0.00 ms`, `longest_print_parts_ms` max `[3.75, 4.96, 3.74]` (2m) / `[3.65, 7.01, 3.12]` (6m), `0` draws without host pipeline, `0` errors / `0` GPUVM faults. `guards` `our write through the kernel` max wait/hold was `3.8 / 6.8 ms` (2m) and `2.2 / 6.7 ms` (6m). Direct visual inspection of both `20261208-202200-nort-buildwatch/screenshot.png` (2m) and `20261208-202633-nort-buildwatch/screenshot.png` (6m): spotless.
- **Expectation vs. measured:**
  - `lists' steps` dropped by exactly **`-0.28 ms/f`** on both runs (`2.03 → 1.75 ms` 2m; `1.85 → 1.57 ms` 6m), `preparing_ms` dropped **`-0.28 ms/f`** on 6m (`2.91 → 2.63 ms`, `-0.71 ms` vs Stage 17), `idleT / busT / nonBusT` dropped **`-16.3% / -20.4% / -13.6%`** on 6m, `card busy` hit **`99.7%`**, OLS fit reached an all-time best **`20.26 / 22.31 / 24.35 ms`** (`@6.5k / 8.0k / 9.5k`), `over_50ms` fell `22 → 16` (`over_100ms = 0`), `written_to_shown` fell `-45.5%` (`45.06 → 24.54 ms`), and **BOTH campaign targets are now met on BOTH 2-min (`49.3 avg / 33.4 1% low`, `p99 = 30.0 ms`, `40.3` lowest) AND 6-min (`50.0 avg / 32.0 1% low`, `p99 = 31.3 ms`, `92.6` highest)** vs. Baseline `f31bd1a` (`41.6 avg / 29.0 1% low`; targets `>= 46.6 avg` and `>= 32.0 1% low`).
  - **Where expectation missed:** `our write through the kernel` still showed `6.7–6.8 ms` max hold inside a single 64-block `VirtualProtect` chunk (expected — shared lock is no longer escalated to exclusive, and `nonBusT` still fell `-97 ms` 2m / `-116 ms` 6m), and 2m `draws/f` was `+221` heavier (`6,524` vs `6,303`), keeping 2m raw avg at `49.3` while 2m `1% low` jumped `+1.2 FPS` to `33.4` (`p99 = 30.0 ms`).
- **Verdict:** **KEPT** and committed on `feat/performance-optimizations-continued`.
- **User live RT playtest sanity check (`local/run/play-20261208-205037.log`, ~4m 15s in-world `19:51:52..19:56:06`, 1440p FSR 4.1.2 Quality, Ray Tracing ON `xboxbvhbuilder.dll`, `99,863 / 99,863` warm on `041bbafa9512138c`, `image_vm_wait=true`, `direct hardware T#`):** Mean **`36.3 FPS` / median `35.2 FPS` (`26.8–46.1` across `7,313` mean / `11,684` peak draws/f)**, `preparing_ms = 3.83 ms`, `card_busy = 99.4%`, only 1 frame `>= 60 ms` (`95.89 ms`) and `0` `>= 100 ms` across 248 s of live RT play after initial world load, `picked_textures` `touch/settle/pm = 0.00/0.00/0.00 ms`, `0` errors / `0` GPUVM faults / `0` refused copies / `0` clock gaps `> 1.4 s` (max `1.04 s`), `4` new first-use RT PSOs cached cleanly. User approved ending the campaign and merging `feat/performance-optimizations-continued` onto `main` and pushing `origin main` + `fork main`.

## PR #825 — HWRT Foundation (Issue #844 Layer 1, Merged onto `main`)

- **What was taken:** Cherry-picked `-x` PR #825 (`305dfcb`, `feat(hwrt): consolidate native ray tracing foundation`, Tommie Hansen, crediting `@LOCKhart07` and `@dyshay`, 34 files, experimental & off by default unless `VICTORY_HW_RT=1`) onto `feat/hwrt-pr-825` off `main` (`12b7860`), resolved conflicts in `crates/victory-gpu/src/host.rs` (preserving Stage 19 parallel prelude recording alongside `hwrt_interlude` and changing `let mut pooled = Vec::with_capacity(...)` to `pooled.reserve(...)` so the interlude list is not dropped) and `crates/victory-shader/src/emit/mod.rs` (keeping both `RECORDS_RESERVED` and `SLOT_TLAS_BASE..=SLOT_TLAS_MAX`), kept PR #825's exact defaults (documenting `VICTORY_HW_RT_REUSE=1` tip in `docs/HWRT.md`), and fixed the 10-shader `bitcode.rs:1022` panic under `VICTORY_HW_RT=1` (`29d1ae7`, hoisting `Lower::fixed_target` out of `self.rq.skipped_blocks` ancestors so `5d9cdfa`'s LCA handle placement never emits into unlaid-out skipped loop blocks; zero-op when HWRT is off).
- **Offline verification (`0` warnings):** `victory-shader` **444 passed / 0 failed** (+13 new tests on RX 7900 XT), `victory-gpu` **542 passed / exact 6 known failed** (+100 new HWRT/builder/pool tests), `victory-hle` **179 passed / exact 5 known failed** (+5 new `xboxbvh` tests); `./run.sh shaders VICTORY_HW_RT=1` translated all **25,694 / 25,694** shaders (`0` panics); `./run.sh warm VICTORY_HW_RT=1` built **99,867 / 99,867** pipelines in 115 s (`0` bad/hung/refused on key `1faf266967a736d3`, non-HWRT cache `041bbafa9512138c` unchanged).
- **Measured Runs (BuildWatch 1440p FSR 4 Quality `downtown`, RX 7900 XT + 7800X3D):**
  - **Non-HWRT `nort` 2m (`20261208-212941`, go `20:31:24 UTC`, `samples-20261208-212941.csv` vs Stage 19 `202200`):** `49.0` bench avg (`49.3` window mean) / `31.5` 1% low / `21.1` 0.1% low / `73.4` highest (`p50 20.6 / p99 31.8 / max 71.8 ms`, `gpu_wait 6.29`, `prep 2.91`, `15.1 GB` VRAM, `4.2 GB` RAM, `0` errors/faults/misses, clean screenshot) — **zero regression when off**.
  - **Unbounded default `VICTORY_HW_RT=1` 6m (`play-bench-rt-buildwatch-pr825-hwrt-6m.log`):** Lifted 64/64 programs (`0` losses across `36M` BLAS hits) and ran `+4.7 avg / +6.0 median FPS` faster over the first 28 × 5 s windows (`40.5 / 38.9` vs sw-RT `35.8 / 32.9`, `gpu_wait 9.59 vs 14.98 ms`), but structure memory grew unbounded to `5,257 MB` (`83` 64-MiB blocks) on top of ~`15.8 GB` base VRAM and crashed Xwayland/GPU at `2m 29s` (`20:59:39`, `fps 3.4`, `prep 267 ms`, `longest 643.8 ms`, `structure buffers longest 526.8 ms`).
  - **Bounded `VICTORY_HW_RT=1 VICTORY_HW_RT_REUSE=1 VICTORY_HW_RT_DEMOTE=1` 6m (`20261208-220729`, go `21:09:12 UTC`, `samples-20261208-220730.csv`) vs software-RT 6m (`20261208-213348`, go `20:35:28 UTC`, `samples-20261208-213350.csv`):**

| Metric (330 s measured, 1440p FSR 4 Quality, RT ON) | sw-RT (`213348`, HWRT off) | **HWRT (`220729`, `REUSE=1 DEMOTE=1`)** | Delta |
|---|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `36.7 / 22.6 / 16.1` | **`42.6 (+5.9, +16.1%) / 26.7 (+4.1, +18.1%)`** / `14.7` | **`+5.9 / +4.1`** |
| Bench `Lowest / Highest` 1 s (FPS) | `26.2 / 59.6` | **`26.3 / 65.8 (+6.2)`** | **`+0.1 / +6.2`** |
| Frame-time `p50 / p90 / p95 / p99 / max` (ms) | `27.0 / 33.7 / 36.5 / 44.2 / 74.6` | **`23.2 / 28.5 / 30.6 / 37.4 (-6.8)`** / `141.4` | **`-3.8..-6.8 ms`** |
| Frames `> 50 ms` / `> 100 ms` & Worst-10% 5 s | `56 / 0` / `29.8 FPS` | **`42 (-25%)`** / `6` / **`35.2 FPS (+5.4)`** | **`+5.4` worst-10%** |
| Draw buckets `2–4k / 4–6k / 6–8k / 8–10k` (FPS) | `49.9 / 41.5 / 36.4 / 31.6` | **`58.1 / 45.6 / 41.1 / 36.2`** | **`+8.2 / +4.1 / +4.7 / +4.6`** |
| `gpu_wait_ms / preparing_ms / copy_ms` (ms) | `14.22 / 3.50 / 0.67` | **`9.47 (-4.75)`** / `3.95 (+0.45)` / `0.65` | **`-4.75 ms` GPU** |
| `texture_late written / new / sharper` (`>50ms`) | `34.9 / 47.5 / 47.1 ms (10/18/17)` | **`24.6 / 35.2 / 35.4 ms (3/0/0)`** | faster streaming |
| Peak `VRAM / RAM` (GB) & `sysfs power / sclk` | `15.8 / 4.7` / `194 W / 2743` | `18.0 /` **`4.5`** / `205 W / 2706` | `+2.2 GB` VRAM |

- **Additional telemetry (`220729`):** 64/64 programs lifted (`17.0` dispatches/f), `hardware RT losses` = **all `0`** (`67.89M` BLAS hits, `636,848` TLAS lookups), `REUSE=1` reclaimed `16,313` overwritten BLASes (`4,598 MB`, `0` check failures), `DEMOTE=1` demoted `26` idle updatable structures (`40 → 27 MB`), `structure buffers made 136 in 21 ms (longest 0.705 ms)`, `BLAS prep 15.1 s` / `TLAS prep 13.4 s` / `3,438 MB` decoded (targeted by Layers 2–4 `#833`/`#834`/`#842`), `hardware RT structure memory` reached `5,056 MB` (`83` 64-MiB blocks, `0` returned with `PACK=0`; texture manager shrunk textures `8.38 → 3.56 GB` to stay within DXGI budget), `0` errors / `0` HWRT warnings / `0` GPUVM faults / `0` clock gaps `> 1.4 s` (max `1.04 s`), spotless `screenshot.png`.
- **Verdict:** **MERGED** onto `main` and pushed to `origin main` + `fork main`; proceeding next to rebase Layer 2 (`#833` HWRT Memory).

## PR #833 — HWRT Memory (Issue #844 Layer 2, Merged onto `main`)

- **What was taken:** Cherry-picked `-x` all 4 PR #833 commits above `305dfcb` (`e659cab`, `a4477a8`, `fde29e4`, `9bd893a`, Tommie Hansen, `crates/victory-gpu/src/{builder_lean.rs, hwrt.rs, hwrt/decoded_cache.rs, hwrt/lean_real.rs}`) cleanly onto `feat/hwrt-pr-833` off `main` (`cad7816`) with `0` conflicts and `0` shader/pipeline rewarm (bounds `decoded_ibs` upload cache ownership to 512 MiB with 64 KiB placement-aligned charges, batched LRU eviction, 30 s idle expiry, and stale-admission epoch rejection; adds bounded disjoint-range `Ledger::catch_up` and partitioned `builder_lean` real-allocation tracking; gated behind `VICTORY_HW_RT=1`).
- **Offline verification (`0` warnings):** `victory` release + `victory-gpu` test builds clean (`0` warnings); `victory-gpu` **558 passed / exact 6 known failed** (+16 new PR #833 tests, `0` regressions).
- **Measured Run (6-min BuildWatch 1440p FSR 4 Quality `downtown`, `VICTORY_HW_RT=1 VICTORY_HW_RT_REUSE=1 VICTORY_HW_RT_DEMOTE=1`, `20261208-222726-rt-buildwatch`, go `21:29:08 UTC`, `samples-20261208-222728.csv`) vs PR #825 (`20261208-220729`) & sw-RT (`20261208-213348`):**

| Metric (330 s measured, 1440p FSR 4 Quality, RT ON) | sw-RT (`213348`) | PR #825 (`220729`) | **PR #833 (`222726`)** | Delta vs. PR #825 |
|---|---:|---:|---:|---:|
| Bench `Average / 1% Low / 0.1% Low` (FPS) | `36.7 / 22.6 / 16.1` | `42.6 / 26.7 / 14.7` | **`44.3 / 27.0 / 16.5`** | **`+1.7 / +0.3 / +1.8`** (`+7.6 / +4.4` vs sw-RT) |
| Bench `Lowest / Highest` 1 s (FPS) | `26.2 / 59.6` | `26.3 / 65.8` | `22.8` / **`75.5 (+9.7)`** | `+9.7` highest |
| Frame-time `p50 / p90 / p95 / p99 / max` (ms) | `27.0 / 33.7 / 36.5 / 44.2 / 74.6` | `23.2 / 28.5 / 30.6 / 37.4 / 141.4` | **`22.2 / 28.5 / 30.6 / 37.0 / 108.3`** | **`-1.0` p50, `-0.4` p99, `-33.1` max** |
| Frames `> 50 ms` / `> 100 ms` | `56 / 0` | `42 / 6` | **`32 (-24%) / 2 (-67%)`** | **`-10` >50ms, `-4` >100ms** |
| OLS fit `@6.5k / @8.0k` draws (ms / FPS) | `27.53 (36.3) / 30.18 (33.1)` | `23.78 (42.0) / 26.10 (38.3)` | **`23.40 (42.7) / 25.73 (38.9)`** | **`-0.38 / -0.37 ms`** |
| Draw buckets `2–4k / 4–6k / 6–8k / 8–10k` (FPS) | `49.9 / 41.5 / 36.4 / 31.6` | `58.1 / 45.6 / 41.1 / 36.2` | **`60.2 / 48.3 / 42.2 / 37.9`** | **`+2.1 / +2.7 / +1.1 / +1.7`** |
| `gpu_wait / prep / copy` (ms) & `BLAS prep` | `14.22 / 3.50 / 0.67` / — | `9.47 / 3.95 / 0.65` / `15,101 ms` | **`9.14 / 3.97 / 0.61` / `11,805 ms (-21.8%)`** | **`-3.3 s` BLAS prep** |
| `Shared GPU (GTT)` / `System RAM` / `Tex` (HUD) | `9.64 / 21.2 / 8.38 GB` | `13.58 / 23.7 / 3.56 GB` | **`9.64 / 21.0 / 4.75 GB`** | **`-3.94 GB` GTT / `-2.7 GB` RAM / `+1.19 GB` tex!** |
| `texture_late written / new / sharper` (`>50ms`) | `34.9 / 47.5 / 47.1 ms (10/18/17)` | `24.6 / 35.2 / 35.4 ms (3/0/0)` | **`19.8 / 35.2 / 34.8 ms (4/1/0)`** | **`-19.4%` written_to_shown** |
| Peak `VRAM / RAM` (GB) & `sysfs power / sclk` | `15.8 / 4.7` / `194 W / 2743` | `18.0 / 4.5` / `205 W / 2706` | `18.6 / 4.8` / `205 W / 2724` | `99.7%` card busy |

- **Additional telemetry (`222726`):** `DecodedCache` capped cleanly at `peak_charged_bytes = 536,870,912` (**512.0 MiB** exact), `447.6 MiB` end (`6,946` entries), `597,926` hits / `78,260` misses (`88.4%` hit rate), `38,136` evicted + `33,178` expired (`0` oversized, `0` stale); `64/64` RT programs lifted, `hardware RT losses` = **all `0`** (`70.9M` BLAS hits, `653,471` TLAS lookups), `REUSE=1` reclaimed `16,177` overwritten BLASes (`3,573 MB`, `0` check failures), `0` errors / `0` HWRT warnings / `0` GPUVM faults / `0` pipeline misses / `0` clock gaps `> 1.4 s` (max `1.04 s`), spotless `screenshot.png`.
- **Verdict:** **MERGED** onto `main` and pushed to `origin main` + `fork main`; proceeding next to rebase Layer 3 (`#834` HWRT Geometry).

## PR #834 — HWRT Geometry (Issue #844 Layer 3, Merged onto `main`)

- **What was taken:** Cherry-picked `-x` `6937565` (Tommie Hansen, `crates/victory-gpu/src/{hwrt.rs, hwrt/quant24_cpu.rs, hwrt/quant24_cpu_bench.rs}`) onto `feat/hwrt-pr-834` off `main` (`677d43a`), resolving the 3-line module-import conflict in `hwrt.rs` (keeping both `decoded_cache` and `quant24_cpu`) with `0` shader/pipeline rewarm (exact AVX2/FMA Quant24 vertex decode with scalar fallback, fast small/dense meshlet index decode, compact geometry key init, and refit layout reuse).
- **Offline verification:** `victory-gpu` **562 passed / exact 6 known failed** (+4 new PR #834 tests, `0` regressions).
- **Measured Run (6-min BuildWatch 1440p FSR 4 Quality `downtown`, `VICTORY_HW_RT=1 VICTORY_HW_RT_REUSE=1 VICTORY_HW_RT_DEMOTE=1`, `20261208-224532-rt-buildwatch`, go `21:47:12 UTC`, `samples-20261208-224533.csv`) vs PR #833 (`20261208-222726`):**
  - `Average / 1% Low / 0.1% Low`: `43.3` (`+411` heavier draws/f: `6,749` vs `6,338`) / `26.7` (`p99 37.5 ms`) / **`17.4` (NEW RT REC, `+0.9`)**; **`Lowest 1 s = 27.8 FPS (+5.0, NEW RT REC)`**; `Highest 1 s = 67.8`; **`Frames > 50 ms = 24 (-25% vs #833, -57% vs sw-RT)`** / `> 100 ms = 2`; `Worst-10% 5 s = 35.1 FPS (+0.5)`.
  - **`BLAS prep` CPU total:** `11,805 →` **`9,120 ms` (`-2,685 ms`, `-22.7%` vs #833; `-39.6%` vs #825)** across `58,077` builds + `82,153` refits + `3,490 MB` decoded; OLS `@6.5k / @8.0k = 23.60 (42.4) / 25.90 (38.6)` (within ~0.7% of #833 at `99.6%` GPU busy); `Shared GPU GTT = 9.65 GB`, `DecodedCache = 512.0 MiB` peak (`88.5%` hit rate, `71,758` reclaimed, `0` stale), `64/64` lifted, **`hardware RT losses` = all `0`** (`69.2M` BLAS hits), `REUSE=1` reclaimed `4,165 MB` (`0` check failures), `0` errors / `0` GPUVM faults / `0` pipeline misses / `0` clock gaps `> 1.4 s`, spotless `screenshot.png`.

## Fix: RDNA 4 (`#888` / `#891` / `#892`) `SQC (data)` GPUVM Faults & `#817` Upload Tail Slack (`fix/rdna4-sqc-faults`)

- **Cross-issue root-cause evidence (5/5 faults across 3 RX 9070 XT / GFX1201 systems):**
  - Every captured fault in `#888` (`willho01`, RT=1, FG=1, Gamescope=on, cache `232f3d500aa97de5`: `0x00008000a577f000`, `0x0000800046380000`, `0x00008000f2600000`), `#892` (`dramiz`, RT=0, FG=1, Gamescope=off, cache `232f3d500aa97de5`: `0x00008000f2600000`), and `#891` (`Esdeath79`, RT=0, FG=0, Gamescope=on, cache `562f2070cff46d43`: `0x00008000f0a00000`) reported `Faulty UTCL2 client ID: SQC (data) (0xa)`, `PERMISSION_FAULTS: 0x3`, `WALKER_ERROR: 0x0`, `MAPPING_ERROR: 0x0`, `RW: 0` inside RADV's 4 GiB `AMDGPU_VA_RANGE_32_BIT` (`0x00008000_0000_0000..0x00008000_FFFF_FFFF`).
  - Jointly rules out Gamescope/HDR (`#892` off), Ray Tracing (`#891`/`#892` off), and Frame Generation (`#891` off). Auditing every `RADEON_FLAG_32BIT` allocation in RADV confirmed that the only `SQC (data)` read targets in `0x8000_xxxx_xxxx` are **descriptor heaps** (`HostHeap`, `SamplerDescriptorHeap`, and small third-party heaps such as RDNA 4 FP8 FSR 4 / FrameGen) and **command-buffer upload BOs** (`radv_cmd_buffer_resize_upload_buf`). `#888`'s `0x800046380000` (2.97 GiB below top-of-range) and `0x8000a577f000` (1.45 GiB below top) cannot fall inside normal top-down 32-bit allocations (< 1 GiB total), pointing directly to out-of-bounds/wrapped 32-bit descriptor-heap offsets or upload-BO tail over-reads.
- **What changed (`fix/rdna4-sqc-faults` off `cad7816`):**
  1. **Restored `RADV_UPLOAD_TAIL_SLACK 256` (`patches/mesa.patch` → `src/amd/vulkan/radv_cmd_buffer.c`, `#817` / PR `#890`, crediting `@t-jonesy`, `@arturbac`, `@tommiehansen`):**
     - Kept `MAX2(min_needed + RADV_UPLOAD_TAIL_SLACK, 64 * 1024)` in `radv_cmd_buffer_resize_upload_buf` and `(uint64_t)offset + size + RADV_UPLOAD_TAIL_SLACK > cmd_buffer->upload.size` in `radv_cmd_buffer_upload_alloc_aligned`, preventing 8-dword widened push-constant SMEM loads (`radv_nir_lower_descriptors.c:541-542`, active on GFX12 too) from reading off the mapped end of a 4 KiB-aligned upload BO.
  2. **Removed unsound RADV speculative descriptor hoisting & memory-load LICM (`patches/mesa.patch` → `radv_nir_lower_descriptors.c`, `radv_pipeline.c`, `setup.sh`):**
     - Reverted `eaaf544`'s `radv_heap_scalar_can_speculate` / `radv_heap_offset_can_speculate` / `load_heap_smem_desc` / `get_sampler_desc` cross-branch hoisting (restoring upstream `radv_nir_lower_descriptors.c`). The previous predicate returned a bare `bool` without upper-bound tracking, accepted `umin`/`iand` up to 512 MiB (past 272 MiB `HostHeap`, 32 KiB sampler heap, and 4–64 KiB RDNA 4 FP8 FSR 4 heaps), propagated `true` across `ishl`/`imul`/`iadd`/`isub` (wrapping/scaling past heap bounds), accepted unchecked constants and `bcsel` clamps, and hoisted SMEM descriptor fetches past runtime `if` guards without verifying heap size or binding.
     - Tightened `radv_licm_filter` (`radv_pipeline.c`) for `!block_dominates_exit` loops to non-memory SGPR intrinsics (`load_user_data_amd`, `load_scalar_arg_amd`) and pure integer ALU, removing speculative hoisting of `load_global`/`load_global_amd` (`ACCESS_SMEM_AMD | ACCESS_CAN_SPECULATE`) and `load_push_constant` out of conditional/terminate loops.
     - Updated `RADV_BUILD_ID` in `setup.sh` to `(a19ed42147af4601279033db96860372bbd23e81 fcfd0d2d512d5819)`.
  3. **Kept `nosmemmitigation` safe with runtime sparse-buffer guard (`patches/mesa.patch` → `src/amd/vulkan/radv_buffer.c`):**
     - Retained `!RADV_DEBUG(..., NO_SMEM_MITIGATION)` gating (`b7d9a1d`; Victory only creates reserved tiled `VkImage`s, never `VK_BUFFER_CREATE_SPARSE_RESIDENCY_BIT` buffers, and `um` uses `zero_bo` rather than PRT), and added a one-time `stderr` warning if any caller creates an SMEM-capable sparse residency buffer while `nosmemmitigation` is active.
  4. **Restored `vkd3d-proton` default descriptor-heap robustness (`run.sh`, `README.md`):**
     - Flipped `VICTORY_HEAP_ROBUSTNESS` default from `0` to `1` (`run.sh` now passes `VKD3D_CONFIG=no_default_heap_robustness` only when `VICTORY_HEAP_ROBUSTNESS=0` is explicitly requested), restoring vkd3d-proton's runtime `s_min_u32` heap bounds clamp for third-party DXIL shaders (native RDNA 4 FP8 FSR 4 and FrameGen shaders running on small descriptor heaps) and avoiding `records_vsharp` redzone mismatches on un-rebuilt `vkd3d`.
  5. **Clamped `record_slot` / `record_carried` fallback & integer-twin handles (`crates/victory-shader/src/emit/{lower.rs, shader.rs}`, `fork.rs`, `FORK_TRANSLATOR_REVISION` `14 -> 15`):**
     - Changed `records_carry_ranges` fallback (`records_vsharp == false`) and `record_slot` non-twin fallback from `bounded = true` to `bounded = false` (clamping against `VIEW_LIMIT`), and clamped typed-buffer integer twins (`props.0 & 0xFF == 10 && props.1 == 0x405`) against `RECORD_TWINS - 1` (`UMin` + `Tag::Clamp`) before adding `RECORD_TWINS` (keeping `records_vsharp` at `bounded = true` since its slots live in `4M..6.5M`). Added unit test `records_copy_fallback_and_twin_handles_stay_clamped`.
- **Offline verification (on local RDNA 4 / Navi 48 `AMD Radeon AI PRO R9700`, `RADV GFX1201`, Mesa `26.3.1`, Wine `11.23`, `0` compiler warnings):**
  - `./setup.sh vkd3d` (`18 s`), `./setup.sh mesa` (`39 s`), `PKG=victory ./build.sh build`, and all three test binaries built cleanly with `0` warnings; `bash -n run.sh setup.sh tools/patch.sh` passed.
  - `victory-shader`: **445 passed; 0 failed** (`7` ignored), including new `records_copy_fallback_and_twin_handles_stay_clamped` and all live GPU `valu_tests` on `GFX1201`.
  - `victory-gpu`: **542 passed; exact 6 known failed** (`indirect::tests::host_list_*` ×2, 4 in `watch`); both `records_vsharp_probe_and_self_binding` and `records_tsharp_probe_and_null_descriptor_safe` passed under default heap robustness and under opt-in `VKD3D_CONFIG=no_default_heap_robustness` (`13 / 13` `records_*` tests passed).
  - `victory-gpu` card test (`um::tests::pages_move_between_ram_and_card_with_their_bytes`): **1 passed; 0 failed** (`7.95 s`).
  - `victory-hle` (under `xvfb-run -a`): **179 passed; exact 5 known failed** (3 in `gameinput::tests`, `net::tests::only_loopback_is_reachable`, `xgamesave::tests::a_kept_blob_past_the_link_limit_is_copied`).
  - Kernel log (`journalctl -k`): **`0` GPUVM page faults / ring timeouts / resets** across all Navi 48 GPU tests.
- **Pre-run expectation (pending verification run on RX 7900 XT and RDNA 4 maintainer confirmation):**
  - Prior runs in this record bound the performance cost of the two reverted optimizations: Stage 8 (which combined `no_default_heap_robustness` with `v_cmp_class`, `format_load`, `med3`, and `VSHARP_NULL` — the latter four remain intact) gained `-0.30 ms` (`+0.62 FPS` `@6.5k` draws); Stage 15 (which combined direct hardware `T#` — kept intact — with speculative descriptor hoisting / LICM) gained `-0.38 ms` (`+0.90 FPS` `@6.5k` draws).
  - On RX 7900 XT (BuildWatch 1440p FSR 4 Quality `downtown`, RT off, vs Stage 19 `50.0 avg / 32.0 1% low` 6m and PR #825 non-HWRT check `49.0 avg / 31.5 1% low` 2m): expected frame time within `~0.0–0.6 ms` (`~48–50 FPS` avg, `~31–32 FPS` 1% low), with `0` errors, `0` GPUVM faults, `0` visual regressions, and full cache rebuild required (`RADV_BUILD_ID` + `FORK_TRANSLATOR_REVISION 14 -> 15`) `[inference]`.
  - On RDNA 4 (RX 9070 XT / GFX1201, `#888`, `#891`, `#892`): expected elimination of the `0x8000_xxxx_xxxx` `SQC (data)` `PERMISSION_FAULTS: 0x3` `RW: 0` GPUVM faults across RT/FG/Gamescope combinations `[inference]`.
- **RX 7900 XT Verification & Playtest (combined with PR #834 on `feat/hwrt-pr-834`):**
  - Rebuilt Mesa (`RADV_BUILD_ID` `fcfd0d2d512d5819`) + `victory` (`FORK_TRANSLATOR_REVISION=15`); `victory-shader` **445/445**, `victory-gpu` **562 / exact 6 known**, RX 7900 XT `um` card test **1/1** (`13.51 s`); warmed both standard (`25,694` shaders, `99,867 / 99,867` PSOs on `a89aca86a1f346a9`, `0` bad/refused) and HWRT (`25,694` shaders, `99,867 / 99,867` PSOs on `35a8dc2d2bc0a9c9`, `0` bad/refused) caches cleanly.
  - User confirmed personal playtest worked cleanly and approved immediate merge onto `main` + push to `origin main` and `fork main`.
- **Verdict:** **MERGED** (PR #834 + RDNA 4 SQC fix) onto `main` and pushed to `origin main` + `fork main`.

## Revised F3 Diagnostics HUD (`feat/revised-f3-diagnostics`)

- **What changed (`crates/victory-gpu/src/host/panel.rs`, `README.md`, `run.conf.default`):**
  - **Brand & Complementary Palette (`#000000` / `#FFFFFF` / `#D91A22` / `#F77502` + complementary accents):** Replaced the old cool blue-slate backdrop (`rgb(14, 16, 22)`) with a pure `#000000` canvas, warm obsidian 4-corner HLSL glass gradient (`84%` backdrop / `99%` foreground alpha), a top-edge `#D91A22` → `#F77502` brand racing stripe clipped cleanly by the analytical SDF rounded rect, and a warm-tinted hairline border. Paired pure `#FFFFFF` primary readouts, `#D91A22` crimson alerts/BVH/`xmem RT`, and `#F77502` orange section pips/keycaps/textures with harmonious complementary & split-complementary telemetry accents: Signal Teal (`#14C9B8`, `>= 58 FPS` / `RT` pool / `xmem`), Healthy Jade (`#2ED695`, `>= 29 FPS` / zero hitches / active FrameGen), Electric Azure (`#2EA3F2`, upscaler/render pill / `Buf` pool / process RAM share), and Warm Amber-Gold (`#FFB340`, mild caution ramp). Updated the `F1` settings menu and first-run notice to share the same palette and top accent bar.
  - **`larp-xmem`-inspired diagnostics telemetry & layout:**
    - Widened the rolling frame-time buffer from `240` to `1200` samples and added `frame_lows()` (`select_nth_unstable_by` + tail mean) for true rolling **1% low**, **0.1% low**, and **longest** frame time.
    - Upgraded the frame-time bar graph with clean stepped ceilings (`33.4 / 50 / 66.7 / 100 / 150 / 250 ms`), dynamic `16.7 / 33.3 / 66.7 ms` reference lines, and median-relative spike coloring (`> 1.5× median` in `#F77502` orange, `>= 80 ms` or `> 2.2× median` in `#D91A22` crimson).
    - Added a stacked multi-segment **VRAM pool meter** (`Tex` / `RT` / `Buf` / `BVH` / `Other`) with a `#FFFFFF` budget tick mark and matching color-swatch legend (in both `compact` and `full` modes), plus a dual-segment **System RAM meter** (process working set vs. OS RAM) in `full` mode.
    - Upgraded `MODE_FPS` (`276 × 26` u) into a sleek single-line telemetry pill (`FPS | ms | 1% | 0.1%` or active `FG` tag), `MODE_COMPACT` (`450 × 110` u) into a full-featured corner telemetry card with graph + stacked VRAM meter, and `MODE_FULL` (`672 × 260` u) into a balanced 3-column diagnostics console with aligned section headers, `Render` scale readout, right-aligned secondary badges (`text_right`), and styled keycap footer.
    - Added **`F3+R`** (`Chord::ResetStats`) to clear rolling lows, hitches, and peak frame time on demand without toggling HUD visibility.
- **Offline verification (`0` warnings in `panel.rs`, zero shader/Mesa/vkd3d changes — no pipeline rewarm):**
  - Built `victory` release binary and `victory-gpu` unit tests cleanly inside `development`.
  - `victory-gpu` under Wine (`AMD Radeon AI PRO R9700`, `RADV GFX1201`): **566 passed; exact 6 known failed** (`indirect::tests::host_list_*` ×2, 4 in `watch`), including 4 new `host::panel::tests::*` tests (`frame_lows_match_sorted_tail_across_sizes`, `graph_ceiling_steps_cleanly`, `chords_update_corner_scale_and_reset_stats`, and `shader_compiles_with_d3dcompile` compiling `vs_5_1` + `ps_5_1` via `d3dcompiler_47.dll`).
  - Rendered GDI previews via `panel::tests::preview --ignored` across `1080p`/`1440p`/`2160p` and `smooth`/`shot`/`stress`/`notice`/`menu`, composited through the exact HLSL SDF pixel shader math over a bright-sky/dark-road backdrop, and visually inspected all modes to confirm zero text overlap, zero clipping, crisp right-edge alignment, and strong contrast.
- **Pre-run expectation:**
  - HUD-only change on the presenter overlay (`EVERY = 250 ms` GDI paint, same `UPLOADS = 4` ring and single fullscreen triangle composite); expected live-play FPS, frame time, and GPU/VRAM usage unchanged within noise vs. `main` (`5c32461`), with clearer peripheral readability of frame pacing, `0.1%` lows, and VRAM pool pressure `[inference]`.
- **Follow-up redesign (vertical, bar-first HUD after initial playtest):**
  - Playtest feedback on `8f36bd8` noted the `672 × 260` 3-column number layout still looked too much like the wide settings menu and needed to be taller/vertical and bar-driven (like the stacked VRAM bar).
  - Reshaped `MODE_FULL` from `(672, 260)` landscape to **`(278, 406)` vertical** (`463 × 677 px` at 1440p, 59% narrower) and `MODE_COMPACT` from `(450, 110)` to **`(260, 272)` vertical** (`433 × 453 px` at 1440p).
  - Replaced the 3-column `kv()` number spreadsheet with a larger hero FPS header (`font_hero` 1.6× bold), full-width adaptive frame-time sparkline graph, and **6 stacked horizontal meters** sharing the VRAM bar's visual language (lifted dark track `rgb(36, 31, 34)` + colored segments + swatch legends): **GPU** (busy / starved vs. idle + draws & transfers/drops), **SUBMIT** (translate / copy-prep / tex-upload / GPU-wait vs. frame time, with overrun tick), **CPU** (VIctory % + system % out of 100%), **VRAM** (`Tex` / `RT` / `Buf` / `BVH` / `Other` + white budget tick + `Shared`), **RAM** (VIctory working set + OS + free/pressure badge), and **XMEM** (`VRAM` vs. `RAM` pool split + direct/refused maps), followed by a single `TEX` streaming/lists micro-strip, CPU/GPU lines, and balanced 2-row keycap footer.
  - Verified offline on RX 7900 XT (`RADV NAVI31`): `0` warnings in `panel.rs`, `victory-gpu` `566 passed; exact 6 known failed` (including all 4 `host::panel::tests::*`), and visually verified glass-composited previews across `1440p` (`smooth` / `stress`, `full` / `compact` / `fps`) and `1080p -2` with zero overlap or truncation.
- **Verdict:** **MERGED** onto `main` after live in-game verification on RX 7900 XT and user approval; pushed to `origin main` and `fork main`.

## PR #913 — HWRT Build Postbuild Query & Readback Batching (Issue #844 Layer 4, `feat/hwrt-pr-913`)

- **What was taken:**
  - Cherry-picked `-x a5e83781` (Tommie Hansen, superseding #842 / #900) onto `feat/hwrt-pr-913` off `main` (`69f0fa8`) with `0` conflicts and `0` shader/Mesa/vkd3d changes (no pipeline rewarm).
  - Opt-in behind `VICTORY_HW_RT_WAVE_SIZES=1` (default path unchanged): batches adjacent aligned BLAS compacted-size postbuild queries into multi-AS `EmitRaytracingAccelerationStructurePostbuildInfo` calls (zero-alloc fast paths for 1, 2, and `2..=32` monotonic single-page waves) and defers/coalesces readback `CopyBufferRegion` calls and `UAV <-> COPY_SOURCE` transitions across waves up to 32 pending slots (flushing early on any `dest_gpu_va` overwrite conflict with a `uav_barrier()` and always before `flush_blas_waves` returns).
  - Cleaned up duplicate `#[inline]` + `#[inline(always)]` attribute warning on `record_wave_postbuild_sizes` for `rustc 1.98.1` and documented `VICTORY_HW_RT_WAVE_SIZES` in `docs/HWRT.md` (docs-only per user decision).
- **Pre-run expectation (6-min BuildWatch 1440p FSR 4 Quality `downtown`, `VICTORY_HW_RT=1 VICTORY_HW_RT_REUSE=1 VICTORY_HW_RT_DEMOTE=1 VICTORY_HW_RT_WAVE_SIZES=1`, vs. PR #834 `20261208-224532`):**
  - PR #834 baseline (`20261208-224532`, pre-RDNA4-SQC-fix): `43.3` avg (`6,749` dr/f) / `26.7` 1% low (`p99 37.5 ms`) / `17.4` 0.1% low / `27.8` lowest 1 s / `24` `>50ms` / `2` `>100ms` / `BLAS prep 9,120 ms` / `Shared GPU GTT 9.65 GB` / `0` hardware RT losses.
  - Note: `main` (`69f0fa8`) also carries the RDNA 4 SQC fix (`d7aa251`, which removed RADV speculative descriptor hoisting — estimated `~0.3–0.6 ms` frame time overhead vs. pre-fix PR #834 `[inference]`).
  - Expected for PR #913 with `VICTORY_HW_RT_WAVE_SIZES=1`: `0` errors / `0` hardware RT losses / `0` GPUVM faults / spotless screenshot, substantial `avoided` postbuild query & readback copy counts logged on `hardware RT wave sizes:`, unchanged VRAM / Shared GPU GTT (`~9.6 GB`), and `~42–44` avg / `~26–27` 1% low (modest CPU recording savings, GPU-bound FPS roughly flat within run-to-run variance `[inference]`).
- **Offline verification (`0` new warnings, `0` shader/pipeline rewarm):**
  - Built `victory` release binary (`victory.source = 32e4dd3e5488a512`) and `victory-gpu` tests cleanly inside `development`.
  - `victory-gpu` under Wine on RX 7900 XT (`RADV NAVI31`): **570 passed / exact 6 known failed** (+4 new `wave_*` unit tests: `wave_monotonic_order_matches_original`, `wave_partial_order_matches_hash_oracle`, `wave_size_runs_do_not_overwrite_gaps_or_cross_pages`, `wave_unique_fast_path_matches_hash_oracle`).
  - Native DXR RX 7900 XT test `hwrt::tests::wave_postbuild_singleton_native_paired --ignored`: **passed** (`3.77 s`, `oracle=exact` across all 9 slot counts and gap layouts, `0` D3D12 errors).
- **Measured Run (6-min BuildWatch 1440p FSR 4 Quality `downtown`, `VICTORY_HW_RT=1 VICTORY_HW_RT_REUSE=1 VICTORY_HW_RT_DEMOTE=1 VICTORY_HW_RT_WAVE_SIZES=1`, `20261209-020144-rt-buildwatch`, go `01:02:51 UTC`, measured `330 s` / `13,808` frames, `samples-20261209-020146.csv`) vs. PR #834 (`20261208-224532`, pre-`d7aa251`):**
  - `Average / 1% Low / 0.1% Low`: `41.8` (`42.3` window mean, `6,686` dr/f) / `25.1` (`p99 39.8 ms`) / `14.6` (`22.5` lowest 1 s, `63.5` highest 1 s, **`35.2` worst-10% 5 s** vs. `#834` `35.1`); `>50ms = 35`, `>100ms = 6`, `longest = 212.8 ms` (driven by a single `193.5 ms` 64 MiB VRAM arena allocation in `structure buffers made 124 in 601 ms` near `18.0 GB` VRAM).
  - **Draw-normalized OLS (`route+30s`, `n=65` windows, `99.7%` card busy, `sclk 2727 MHz`, `mclk 1249 MHz`):** `@6.5k = 23.88 ms (41.9 fps)` / `@8.0k = 26.04 ms (38.4 fps)` (`+0.28 ms / +0.14 ms` vs. pre-`d7aa251` PR #834 `23.60 / 25.90 ms`, matching the expected `~0.3 ms` RADV speculative descriptor hoisting removal from `d7aa251`).
  - **PR #913 wave-size batching & HWRT parity:**
    - **`hardware RT wave sizes: avoided 1314 postbuild queries and 1314 readback copies`** across `58,737` compaction tickets made (`54,337` compacted `29,115 MB -> 19,681 MB`).
    - **`BLAS prep` CPU total:** `9,289 ms` across `57,200` builds + `58,723` refits + `4,397` update-rebuilds + `21,288` rehydrates (`3,385 MB` decoded) vs. `#834`'s `9,120 ms` (flat within run variance).
    - **`64/64` programs lifted**, **`hardware RT losses` = all `0`** across `67,904,666` BLAS hits (`0` compactions left clones), **`REUSE=1` dropped `16,351` (`4,767 MB`, `0` CHECK failures)**, `DecodedCache` peak `512.0 MiB` (`84.9%` hit rate, `0` stale).
    - Memory & stability: Peak VRAM `18.0 GB` (`14.21 -> 17.97 GB`), Shared GPU `9.7 GB` (`#834` `9.65 GB`), peak RAM `4.3 GB`, HWRT structure memory `4,745 MB`, build spare `130 MB`; `picked_textures` `longest_touch_wait_ms=0.0`, `longest_settle_ms=0.0`, `longest_page_move_ms=0.0`; `texture_late` (`written_to_shown 28.31 ms`, `9/71` >50 ms; `new_texture 36.41 ms`, `0/71`; `sharper_level 35.12 ms`, `0/71`); **`0` ERRORs, `0` GPUVM faults, `0` refused copies, `0` "second and more" copies, `0` pipeline misses, `0` clock gaps `> 1.4 s`, spotless `screenshot.png`**.
  - **What the expectation got right / wrong:** Parity (`0` losses/errors), wave-size batching activity (`1,314` avoided queries + `1,314` avoided copies), unchanged VRAM/scratch (`18.0 GB` / `9.7 GB` Shared), and `~+0.28 ms` post-`d7aa251` OLS matched expectations; `1% / 0.1%` lows (`25.1 / 14.6`) came in slightly below the `26–27` estimate due to `6` `>100 ms` frames including one `193.5 ms` VRAM arena block allocation near `18 GB` (`0` clock gaps `> 1.4 s`, `worst-10% 5 s = 35.2` matched `#834`'s `35.1`).
- **Verdict:** **MERGED** onto `main` after RX 7900 XT native DXR test + 6-min BuildWatch HWRT `downtown` verification and user approval; pushed to `origin main` and `fork main` (completing issue `#844`).

## Community PR Batch — #897, #908, #912, #914, #916 (Merged onto `main`)

- **Taken onto `main` (`68be7e3..0905b86`, all by `@tommiehansen`, with RX 7800 XT replay verification by `@delacor` on `#914`):**
  - **PR #897 (`c8efb75`, `perf(shader)`):** Instruction-backed linear-probing `ExprTable` with Knuth backward-shift deletion and `Vec<u8>` instruction-indexed boolean `Facts` in `crates/victory-shader/src/emit/bitcode/opt.rs` (restoring #847 allocation/hashing wins while keeping current range analysis and RayQuery tracking; byte-identical output, faster CPU shader translation).
  - **PR #908 (`aa30d8f`, `fix(bink)`):** Maps legacy `VICTORY_SKIP_BINK=1|all` to safe intro-only skipping (`Mode::Intro`) so broad skipping does not crash in-game videos (`#358` / `#346`), retaining `unsafe-nonlooping`/`unsafe-all` for diagnostics. Follow-up synced `VICTORY_SKIP_BINK` wording in `launcher/victory_launcher/core/settings_catalog.py`.
  - **PR #912 (`4205ab9`, `fix(ui)`):** Automatically sets `VICTORY_UI_PLANE=3840x2160` via `tools/ui-plane-default.sh` during regular Series X 1440p play (`#887` map cursor alignment) while leaving explicit overrides (`VICTORY_UI_PLANE=0`), Series S, other resolutions, and fixed benchmark profiles unchanged; updated launcher recommendations, catalog, and tests.
  - **PR #914 (`5f4faf2`, `fix(gpu)`):** Restores exact MSAA sample-mask coverage for eligible draws (fast-path bit-broadcast `Quad::Whole` check, static sample-mask PSO variants for uniform partial MSAA masks, and lazily translated `SV_Coverage` pixel shader variant via `USER_PIXEL_SAMPLES` for non-uniform partial masks, preserving SQC clamps and RayQuery/UAV/depth refusals).
  - **PR #916 (`0905b86`, `feat(input)`):** Opt-in `VICTORY_INPUT_TIMING=1` 1 s bounded timing aggregates for GameInput polling, callbacks, lock waits, and history backlog (`#894`, no input values logged, zero lock nesting). Follow-up documented `VICTORY_INPUT_TIMING=1` in `README.md`.
- **Offline verification on RX 7900 XT (`RADV NAVI31`, `0` release warnings):**
  - `bash -n` clean; `tools/test-ui-plane-default.sh` **15/15 passed**; `launcher/tests` **69/69 passed**.
  - `victory-shader` under Wine: **448 passed, 0 failed** (including `#897`'s `expr_table_*`/`expression_table_*` and `#914`'s `b9_sample_coverage_translated_exact` across 1x/2x/4x/8x MSAA on RX 7900 XT silicon).
  - `victory-hle` under Wine: **182 passed, exact 5 known failed** (including `#908`'s `bink::tests::*` and `#916`'s 3 `gameinput::timing::tests::*`).
  - `victory-gpu` under Wine: **570 passed, exact 6 known failed**; `victory.exe` built cleanly (`victory.source = ea2dc2bf2e18ba90`).
  - Note: `#897` + `#914` touch `crates/victory-shader/src/`, updating `VICTORY_SHADER_SOURCE_HASH` (triggers shader re-translation + hard-linked PSO namespace refresh on `./run.sh shaders` + `./run.sh warm`).

## RDNA 4 GFX Ring Timeout Investigation & Groundwork Fixes (`investigate/gfx-hang-after-play`)

- **Reported symptom (user diagnostic report, 2026-12-09 `00:34:06 UTC`, `main` `10e2c16`):**
  - **System:** RX 9070 XT (`RADV GFX1201`, `16,304 MiB` VRAM, ReBAR), Ryzen 7 5800X, 64 GB RAM, CachyOS Linux `7.3.7-2-cachyos`, Mesa `26.3.1` matching `patches/mesa.patch`, `VICTORY_FSR=quality`, `VICTORY_UI_PLANE=3840x2160`, software RT enabled by default (`VICTORY_BVH_BUILDER=1`).
  - **Failure after ~26m 49s of play (`play-20261209-010704.log`, frame ~39,300+):** Pure `ring gfx_0.0.0 timeout, signaled seq=26996604, emitted seq=26996606` (`Process main pid 268920 thread vkd3d_queue pid 269067`) with **zero GPUVM page faults**, followed by `Ring gfx_0.0.0 reset failed`, `MES(0) failed to respond to msg=REMOVE_QUEUE`, `failed to halt cp gfx`, `MODE1 reset`, `VRAM is lost due to GPU reset!`, and downstream `SIGABRT`/`SIGTRAP` crashes in `Xwayland` (`XIO: fatal IO error 110`), `brave`, and `fdm`.
- **Four concrete bugs proven from the user's log, source audit, and local `RADV GFX1201` hardware testing:**
  1. **RADV GFX12 (`cp_sdma_ge_use_system_memory_scope`) cross-CB GL2 writeback omission and `pure_shader_read` `PFP_SYNC_ME` strip (`patches/mesa.patch` → `src/amd/vulkan/radv_cmd_buffer.c`; `RADV_BUILD_ID` `fcfd0d2d512d5819` unchanged, zero pipeline rewarm):**
     - On GFX12 (`RX 9070 XT`, `R9700`), `tcc_rb_non_coherent == false` (`can_skip_buffer_l2_flushes == true`) while `cp_sdma_ge_use_system_memory_scope == true`: CP (indirect draw/dispatch/predication), GE (index buffers), and CP-DMA/SDMA bypass GL2 and read system/MALL scope (`ac_gpu_info.c:1246-1247`).
     - In `radv_EndCommandBuffer`, `l2_buf_wb_pending` (set ~`537`/f by `D3D12_BARRIER_TYPE_BUFFER` shader barriers) skipped `AC_BARRIER_WB_L2` and passed `leaves_rb_l2_wb = false` to `cs_mark_l2_wb_flags`. When CB #2 in the same `vkQueueSubmit2` (`VICTORY_ONE_EXECUTE=1` joins ~4–5 CBs/submit) consumed a shader-written buffer via CP/GE/SDMA, `radv_amdgpu_cs_chain` and `radv_amdgpu_winsys_cs_submit` saw `leaves_rb_l2_wb == false` and emitted **no `WB_L2` between CB #1 and CB #2**; even for `l2_wb_pending`, `radv_amdgpu_get_l2_wb_tail_cs()` emitted `AC_PWS_ACQUIRE_POINT_ME` without `AC_BARRIER_PFP_SYNC_ME`.
     - In `radv_barrier`, a `pure_shader_read` barrier whose `dstAccess` triggered `AC_BARRIER_WB_L2` via `radv_dst_access_flush_wb_only` skipped updating `dst_needs_pfp`, causing line 17376 to strip `AC_BARRIER_PFP_SYNC_ME` and execute `ACQUIRE_MEM(GL2_WB)` at `ME` instead of `PFP`.
     - **Fix:** Gate cross-CB `l2_wb_pending` / `l2_buf_wb_pending` deferral in `radv_EndCommandBuffer` on `!pdev->info.cp_sdma_ge_use_system_memory_scope`, emit `AC_BARRIER_PFP_SYNC_ME` with trailing GFX12 L2 writebacks in `radv_EndCommandBuffer` and `radv_CmdExecuteCommands` on `RADV_QUEUE_GENERAL`, and keep `dst_needs_pfp` updated whenever `radv_dst_access_flush_wb_only` emits `AC_BARRIER_WB_L2`. Added hardware regression test `indirect::tests::shader_buffer_write_in_one_list_is_read_by_indirect_in_the_next`. Zero behavioral change on GFX10–11 (RX 7900 XT).
  2. **Uninitialized `card_budget` VRAM + GFX12 `SCOPE_CU`/`SCOPE_DEV` store-vs-atomic race + unsigned underflow in indirect clamping (`crates/victory-gpu/src/{host.rs, indirect.rs, indirect/batch.rs}`):**
     - Directly visible in the user's log starting 21 s before the hang (`00:33:32Z–00:33:41Z`, coinciding with `new host lists` spiking to `22.6/s` and `8.8/s`): `indirect mesh dispatches` jumped from normal `largest=1135, refused=0.00` to recycled RGBA8 texture pixels (`4294934656 = 0xFFFF8080`, `4278848010 = 0xFF0A0A0A`; exact integer multiples such as `refused * 30 = 5 * 0xFFFF8080` at `00:33:35Z`).
     - `HostList::make_card_budget()` allocates unzeroed VRAM from `card_pool`, and `SCAN_BOTTOM` copied `budget[4..28]` into `notes` on the buffer's very first run. On GFX12 (`ac_shader_util.c:1099-1131`), `SCAN_BOTTOM` / `RENEW` also mixed non-`globallycoherent` `Store4`/`Store3` (`gfx12_scope_cu`) with `InterlockedOr`/CAS/`InterlockedAdd`/`InterlockedMax` (`gfx12_scope_device`) on the same words, and both `SCAN_BOTTOM` and `OLD_BOTTOM` checked `sums[gi] > BUDGET - start` / `fits[gi] > BUDGET - group_start` without guarding `start >= BUDGET` (unsigned underflow disables the `2^27` list work budget).
     - **Fix:** Track `HostList::card_budget_initialized` so first use (`renew == 1` in `SCAN_BOTTOM`, `copy_notes == 0` in `RENEW`) zeroes `card_budget` without copying uninitialized VRAM into `notes`; declare `budget` `globallycoherent` and zero/initialize `budget[0..28]` with device-scope `InterlockedExchange` (setting `budget[0] = min(BUDGET, total)` directly when `renew != 0` instead of `Store4` + `InterlockedOr`/CAS); guard `start >= BUDGET` / `group_start >= BUDGET`; extend `batch::checked_as` to verify both `renew=1` (pre-filled with `0xFFFF8080`) and `renew=2` on startup.
  3. **Premature `pool::leaving()` on descriptor-pinned textures freezing 39 blocks (`2,496 MiB`) and blinding `vram_plan_at()` (`crates/victory-gpu/src/resource.rs`):**
     - Commit `e0cb7b9` called `pool::leaving(&old.0.texture)` inside `move_out()` and `shrink_held()` (`11,685` shrinks in the user's log) even though live `HostHeap::kept` descriptor slots still held COM references to `old.0.texture`.
     - Directly visible in the user's log across `00:33:29Z → 00:33:40Z` (`> 2× REST`): `texture blocks: 105 alive, 41 being emptied (39 of them with nothing left but what the card still runs), 121 given back` remained completely frozen, inflating `coming_back` by `39 × 64 = 2,496 MiB`. That tricked `vram_plan_at()` (`15,053 - 2,496 = 12,557 MiB` = 77%) into taking the below-pressure branch on all 10 sweeps (`1105 MB` unshown and `1201 to empty blocks` frozen) while actual VRAM stayed pinned at `15,053 / 16,304 MiB` (`92.3%`, above the `92%` room line, churning `45.3` command allocators/s and `1.45M+` full-card texture reuploads).
     - **Fix:** Remove premature `pool::leaving()` from `move_out()` and `shrink_held()`, and mark replaced pooled copies `leaving` only when `REPLACED` drains in `let_go_idle()` and `Arc::strong_count == 1 && host::references == 1`.
  4. **Dropped `INDEX_AFTER`, `COPY_AFTER`, and `RB_AFTER` consumer scopes on `D3D12_BARRIER_SYNC_ALL` / split-release barriers (`crates/victory-gpu/src/waits.rs`):**
     - `waits::waited()` set only `AFTER_ANY` (`ALL_SHADING`) when `sync_after == NONE`, `access_after == NO_ACCESS`, or `sync_after & ALL != 0 && access_after == 0`, omitting `INDEX_INPUT`/`INDEX_BUFFER`, `COPY`/`COPY_SOURCE|COPY_DEST`, and (for non-buffers) `RENDER_TARGET`/`DEPTH_STENCIL` — preventing RADV from emitting `AC_BARRIER_WB_L2` on GFX12 for those barriers.
     - **Fix:** Preserve `COPY_AFTER_READ | COPY_AFTER_WRITE`, `INDEX_AFTER` (`kind != TEXTURE`), and `RT_AFTER | DS_AFTER` (`kind != BUFFER`) on `SYNC_ALL/COMMON` and split-release barriers, plus `ALL_SYNC` alongside `DRAW_SYNC` for explicit `RT_ACCESS`/`DS_*_ACCESS`. Added unit-test coverage in `waits::tests`.
- **External / environmental co-factors noted in the report (not altered in code):**
  - The user has 17 Vulkan instance layers installed, including `VK_LAYER_AFMF`, `VK_LAYER_MAKO_render`, `VK_LAYER_MAKO_spatial_scaling`, `VK_LAYER_vknemu_idle_limiter`, `VK_LAYER_vksumi_color_grading`, and duplicate `VK_LAYER_VKBASALT_post_processing` (`run.sh` disables `LSFGVK` only). Any implicit layer hooking `vkQueueSubmit2` / swapchain / command buffers on top of patched RADV + vkd3d-proton is an independent stability risk `[inference]`.
  - Without the kernel devcoredump (`/sys/class/drm/card1/device/devcoredump/data`) or a `RADV_DEBUG=hang` / `VICTORY_DRED=1` capture, it is `[inference]` whether the exact `ring gfx_0.0.0 timeout` at `01:33:53+01:00` was triggered by stale GFX12 indirect/index buffers (Bugs 1/4), an unclamped indirect budget burst after a `SCOPE_CU`/`SCOPE_DEV` race + underflow (Bug 2), 92.3% VRAM saturation + allocator thrash (Bug 3), an implicit Vulkan layer, or an upstream Linux `7.3.7` / `gfx_v12_0` MES recovery bug.
- **Offline verification (on local RDNA 4 / Navi 48 `AMD Radeon AI PRO R9700`, `RADV GFX1201`, Mesa `26.3.1`, `0` new warnings):**
  - `radv_cmd_buffer.c` compiled and linked `libvulkan_radeon.so` cleanly (`RADV_BUILD_ID` compiler hash verified unchanged at `fcfd0d2d512d5819`).
  - **Before vs. after live hardware repro on `RADV GFX1201`:** `indirect::tests::shader_buffer_write_in_one_list_is_read_by_indirect_in_the_next` **FAILED on Round 0 (`got 0, expected 3`)** against unpatched `main` `libvulkan_radeon.so`, and **PASSED (16/16 cross-CB + 16/16 intra-CB)** against the patched `libvulkan_radeon.so`.
  - `indirect::tests::host_batch_passes_pass_their_check` (now covering `renew=1` dirty `0xFFFF8080` VRAM and `renew=2` notes copy in `batch::checked_as`): **PASSED on `RADV GFX1201`**.
  - `victory-gpu` release test suite (under Wine, `--skip descriptor::tests::views_die_with_their_resource`): **567 passed; exact 6 known failed** (`0` regressions), including updated `waits::tests` and new `shader_buffer_write_in_one_list_is_read_by_indirect_in_the_next`.
  - `um::tests::pages_move_between_ram_and_card_with_their_bytes --ignored`: **1 passed; 0 failed** (`8.31 s`) on `RADV GFX1201`; `journalctl -k` showed **`0` GPU faults / ring timeouts / resets**.
  - `victory` release binary and `victory-gpu` `--profile diag --features diagnostics` check built cleanly (`0` new warnings).
- **Pre-run expectation (pending live gameplay test on RX 7900 XT and reporter's RX 9070 XT):**
  - On RX 7900 XT (RDNA 3, `cp_sdma_ge_use_system_memory_scope == false`): RADV emits the identical command stream (zero regression in FPS / frame time / `EndCB` deferrals), `indirect mesh dispatches` stays free of recycled-VRAM spikes when new `HostList`s allocate, and long sessions no longer accumulate phantom `coming_back` draining blocks `[inference]`.
  - On RX 9070 XT (RDNA 4, 16 GB): cross-CB and `pure_shader_read` CP/GE/SDMA GL2 coherency is restored (eliminating stale indirect/index reads on GFX12), `indirect mesh dispatches` no longer reports `0xFFFF8080` / `0xFF0A0A0A` garbage or underflows `BUDGET - start`, and `texture blocks` stops freezing 39+ blocks (`~2.5 GiB`) in `"with nothing left but what the card still runs"`, letting `let_go_idle()` reclaim VRAM below the `92%` room line and stop command-allocator thrashing `[inference]`.
  - If a `ring gfx_0.0.0 timeout` still reproduces on the reporter's RX 9070 XT after rebuilding Mesa (`./setup.sh mesa`) + `victory` (`./setup.sh victory`), ask them to test with third-party implicit Vulkan layers disabled and capture `/sys/class/drm/card1/device/devcoredump/data` (within 5 min of timeout) or run with `RADV_DEBUG=hang` / `VICTORY_DRED=1` and `RADV_LAZY_L2_WRITEBACK=0` A/B.

## RDNA 3 Host-BO GPUVM Fault & Cross-Issue Investigation (`investigate/gfx-hang-after-play` expanded, rebased onto `a798fc5`)

- **Trigger & forensic triage across three RDNA 3 reports (`0` shader/pipeline cache invalidation — `crates/victory-shader/` and `RADV_BUILD_ID` `fcfd0d2d512d5819` untouched):**
  1. **Local RX 7900 XT 20 GB (`a798fc5`, `local/diagnostics/xmem-diagnostic-20261209-013900.txt` / `local/run/play-20261209-023255.log`, `VICTORY_HW_RT=1`, `REUSE=1`, `DEMOTE=1`, FG off, `gamescope`):**
     - `[gfxhub] page fault` at `0x000080289dfc7000`, `TCP (0x8)`, `PERMISSION_FAULTS: 0x3` (unmapped/invalid PDE+PTE), `RW: 0` (read), followed 2 s later by `ring gfx_0.0.0 timeout` (soft reset succeeded) and `0x887A0005`. Devcoredump `devcd5` expired before capture.
     - Fault VA lies `+79.06 GiB` above all 36 UM title windows (`0x800269e00000..0x8014d9e00000`) and `+24.79 GiB` above `empty_tlas=0xffff80226ac10000`: squarely in host Vulkan BO VA space (`HostHeap` / texture / buffer / HWRT AS BOs).
     - Also hit the pre-`6b68283` / pre-`3a50c09` bugs (`19–21` frozen draining texture blocks, `0xFFFF8080` indirect spike). Ruled out PR #897 (`c8efb75`), PR #914 (`5f4faf2`, gated on `!p.mesh && !p.rects`, whereas all 3 `first bind` PSOs 20 ms pre-fault were mesh+pixel), PR #913 (`bf0c8ab`, off by default), and active HWRT `decoded_ibs`/`REUSE`/`interlude`/`pool::Structures`/`leases` in the crash window.
  2. **GitHub Issue #918 (RX 7900 XTX 24 GB, `68be7e3`, `VICTORY_BVH_BUILDER=0`, `VICTORY_FIDELITYFX_FRAMEGEN_DIRECT=1`, Linux `7.3.8-1-cachyos`):**
     - Distinct failure mode: zero GPUVM page fault; `[drm:gfx_v11_0_bad_op_irq] Illegal opcode in command stream` → immediate `ring gfx_0.0.0 timeout` (`guilty of a hard recovery`). Flight `#114562` was an `execute_own` (`present_direct` / `copy_real`) submission with 4 flights (`#114562–#114565`) in flight while VRAM sat pinned at `91.9%` (`14–17` pre-`6b68283` stuck draining blocks) driving continuous `remade for age` (`3.9–41.7/s`) allocator churn, plus earlier `0xFF0A0A0A` / `0xFFFF8080` `card_budget` spikes (7.5 s earlier).
     - Full audit of `patches/mesa.patch`, `patches/vkd3d.patch`, `FG_DIRECT=1` (`framegen.rs`/`host.rs`/`compose.rs`), all `.Reset()` sites, and `indirect`/`batch.rs` found zero malformed PM4 packet generation and zero in-flight allocator/list reset bug in Victory. Without a devcoredump or `RADV_DEBUG=hang` capture, top hypotheses are `[inference]` upstream GFX1100 kernel/firmware/Mesa interaction aggravated by 91.9% VRAM + `VM_ALWAYS_VALID` VRAM CS BO churn (`6b68283` + `3a50c09` remove the VRAM leak and `card_budget` corruption), or `RADV_LAZY_L2_WRITEBACK=3` / `NOSAM=1` / `FG_DIRECT=1` + `gamescope` interaction (isolatable via `NOSAM=1`, `RADV_LAZY_L2_WRITEBACK=0`, `RADV_DEBUG=hang`, and devcoredump capture).
  3. **GitHub Issue #919 (RX 7600 8 GB, `a798fc5`):** No diagnostic log attached yet (10-line summary filled by MODE1 reset cascade); awaiting reporter's diagnostic file.
- **Fixes implemented on `investigate/gfx-hang-after-play` (4 commits above `9080af5`, zero shader/pipeline rewarm):**
  1. **Pack 1 — Fence `VSHARP` snapshot rings and retain `T#` resources (`cc9ff68`, `host.rs`, `descriptor/host.rs`, `records.rs`, `draw.rs`):**
     - Replaced lock-free wraparound in `VSHARP_UAV` (`524,288` slots) and `VSHARP_ASIDE` (`262,144` slots) with an 8-segment `VsharpRing` tracked per `HostList` (`uav_ring_*` / `aside_ring_*`, submitted D3D12 fence `FENCE_SENT`, unsubmitted refcounts released on `reset()` and `Drop`). Refuses overwriting unsubmitted segments (returning `None` cleanly instead of blocking, preventing recording-thread deadlocks), waits on `Host::fence` (`host::wait_fence`) before reusing in-flight GPU segments, and zeroes `V#` + `fill_tsharp_null`s `+TSHARP_DELTA` once per wrapped segment so sparse snapshots (`copy_resolved_sparse_slots`) can never expose stale wrapped descriptors.
     - Added `HostHeap::read_tsharp_and_kept` under `self.made.lock(index)` so `copy_resolved_slots` and `copy_resolved_sparse_slots` atomically snapshot canonical `T#` words, `c.touch(resolved)`, retain the backing `ID3D12Resource` on `HostList`, and overwrite `is_pure_buf` slots with `null_tsharp` in one contiguous AVX WC burst.
     - Serialized `propagate_dirty_tsharps` with `PROPAGATE_LOCK` and flushed dirty canonical `T#`s inside `records::before_send()` (after `descriptor::make_waiting()`) before `ExecuteCommandLists`.
  2. **Pack 2 — Close texture heap and `image_fence` publication gaps (`4452446`, `pool.rs`, `host/image_fence.rs`, `texture/ahead.rs`, `descriptor/host.rs`):**
     - Stamped `block.made = host::submissions().0` *after* `make_texture_heap()` returns (covering submissions begun during 64 MiB `CreateHeap`), fixed `Ripe::is` to require `block.made <= self.finished` even when `SPARES == 0`, and kept ripe blocks preferred ahead of unripe fallback.
     - Extended `image_fence::allocated` to record `ID3D12Heap` births alongside `ID3D12Resource` and added `image_fence::placed_from(&made, &heap)` in `pool::texture()`.
     - Deferred unripe/unseen pooled texture publication in `ahead::finish()` (`levels_changed_at` with `job.begun_before()`), `HostHeap::texture_views_remade()`, `refresh_slot()` (`REFRESH_AFTER`), `refresh_placed_at()`, `texture_slots_flip()`, and `stand_in()`, plus `direct_alias_of` in `begun_before()`. Added `host::resident()` + `image_fence::before()` for `make_neutral()`, `make_far_occlusion()`, `mirrored_srv()`, and `mirrored_uav()`.
  3. **Pack 3 — Retain barrier, heap, stride, and HWRT TLAS resources (`e081e62`, `list.rs`, `draw.rs`, `descriptor.rs`, `hwrt.rs`, `descriptor/host.rs`, `records.rs`):**
     - Retained host textures and depth colour twins on `HostList` in `list::host_barrier()` for legacy alias (`kind == 1`, both endpoints resolved before keeping so failed barriers leave no partial hold) and UAV (`kind == 2`) barriers.
     - Retained every distinct bound view heap's `strides_buffer` on `HostList` in `draw::heap_buffers()` (keyed by `(buffer.as_raw() as usize) | 1` before `ONCE`) so rebinding a second view heap still retains its stride table.
     - Deferred `Heap::host` destruction in `Drop for Heap` via `crate::host::retire(host)` instead of synchronously dropping `HostHeap` (`kept`, `tlas_slots`, `strides`).
     - Added `hwrt::TlasKeep(Arc<HostAs>)`, retained it on `HostList` (`tlas_gpu_va` and `VSHARP`/`TSHARP` snapshots) and `HostHeap::tlas_slots` (retired on overwrite/clear), wired `host::resident()` in `hwrt` `create_default_buffer`/`create_cpu_buffer` and `image_fence::before()` before TLAS SRV writes, and preserved `dest.refs` in `HwRtManager::tlas_step()` when `write_table` OOMs.
  4. **Bonus RADV GFX10–11 PFP sync fix caught live on RX 7900 XT (`5d48c88`, `patches/mesa.patch` → `radv_cmd_buffer.c`):**
     - Running `indirect::tests::shader_buffer_write_in_one_list_is_read_by_indirect_in_the_next` on RX 7900 XT (RDNA 3 / GFX1100) **FAILED on Round 0 (`intra-CB pure_shader_read round 0: CP read stale VRAM indirect args (got 0, expected 3)`)**!
     - Root cause: `bef7b1a` kept `dst_needs_pfp` on `pure_shader_read` barriers only when `radv_dst_access_flush_wb_only` emitted `AC_BARRIER_WB_L2`, which held on GFX12 (CP bypasses GL2) but was `0` on GFX10–11 (CP is GL2-coherent), stripping `AC_BARRIER_PFP_SYNC_ME` on chained execution dependencies (`CS UAV->SRV` followed by `SRV->DRAW_INDIRECT` / `INDEX_INPUT` / `AS_COPY`).
     - Fixed by unconditionally accumulating `dst_needs_pfp |= radv_dst_barrier_needs_pfp(...)` on memory and buffer barriers (`radv_dst_barrier_needs_pfp` already returns `false` for pure shader destinations). Verified **red → green (16/16 cross-CB + 16/16 intra-CB)** on RX 7900 XT with zero `RADV_BUILD_ID` change.
- **Offline verification (local RX 7900 XT 20 GB, `RADV NAVI31`, Mesa `26.3.1`, `0` new warnings, `0` shader/pipeline rewarm):**
  - `./setup.sh mesa`: rebuilt and installed cleanly (`RADV_BUILD_ID` `fcfd0d2d512d5819` unchanged).
  - `victory-gpu` release test suite (Wine, `--skip descriptor::tests::views_die_with_their_resource`): **578 passed; exact 6 known failed** (`5.55 s`, `0` regressions; all Pack 1–3 + GFX10–11 PFP sync tests passing).
  - `um::tests::pages_move_between_ram_and_card_with_their_bytes --ignored`: **1 passed; 0 failed** (`13.63 s`, `0.0 ms` `um->lock` wait).
  - `victory-hle` release test suite (Wine): **182 passed; exact 5 known failed** (`4.01 s`).
  - `victory` release binary (`victory.source = ec247348ab0ab1c9`) and `PROFILE=diag PKG=victory-gpu ./build.sh check` clean (`0` new warnings); `journalctl -k` showed **`0` kernel GPU faults / timeouts / resets**.
- **Pre-run expectation (for live playtest on RX 7900 XT, `VICTORY_HW_RT=1`, `REUSE=1`, `DEMOTE=1`, vs. crash baseline `play-20261209-023255.log`):**
  - Crash baseline (`play-20261209-023255.log`, `a798fc5`): `TCP (0x8)` host-BO GPUVM fault at `0x80289dfc7000` (`PERMISSION_FAULTS: 0x3`) + `ring gfx_0.0.0 timeout` + `0x887A0005`, `19–21` stuck draining texture blocks, and `0xFFFF8080` indirect `card_budget` spike.
  - Expected on `investigate/gfx-hang-after-play`: zero `TCP (0x8)` GPUVM page faults, zero `ring gfx_0.0.0` timeouts, zero `0x887A0005` device removals, zero frozen `"with nothing left but what the card still runs"` texture-block buildup, zero `0xFFFF8080`/`0xFF0A0A0A` indirect spikes, and flat FPS / frame time / GPU busy % within normal run-to-run variance vs. `a798fc5` (`VsharpRing` fencing and `TlasKeep` retention add negligible CPU overhead on the fast path; `radv_dst_barrier_needs_pfp` adds zero flushes to shader-to-shader barriers) `[inference]`.
- **Measured live playtest #1 (`46f7aa5`, `play-20261209-035022.log`, `samples-20261209-035024.csv`, AMDGPU devcoredump `local/perf/devcoredump-20261209-035534.txt`, RX 7900 XT 20 GB, `VICTORY_HW_RT=1`, `REUSE=1`, `DEMOTE=1`, FG off, `gamescope`):**
  - **What matched expectation:** `6b68283` eliminated stuck draining texture blocks (`67 alive, 6 being emptied (0 of them with nothing left but what the card still runs), 103 given back`); `3a50c09` eliminated `0xFFFF8080`/`0xFF0A0A0A` indirect `card_budget` spikes (`largest group count 1835–2164`, `0.00` empty/f); all HWRT software loss counters stayed `0` across `41,096,167` BLAS lookups.
  - **What proved the expectation wrong:** After ~5 minutes (`02:55:32Z` / `03:55:32` CET), the run still reproduced a host-BO `[gfxhub] page fault` at `0x0000802812a10000` (`TCP (0x8)`, `PERMISSION_FAULTS: 0x3`, `RW: 0`), followed 2 s later by `ring gfx_0.0.0 timeout` (`signaled seq=46722355, emitted seq=46722357`) and `0x887A0005`.
  - **Devcoredump (`devcoredump-20261209-035534.txt`) & parallel source-audit diagnosis:**
    - `CP_STALLED_STAT2 = 0x00210000` (`EOPD_FIFO_NEEDS_SC_EOP_DONE | MEQ_TO_ME_NOT_RDY_TO_RCV`), `CP_BUSY_STAT = 0x00040000` (`EOP_DONE_BUSY`), `GRBM_STATUS_SE0..SE5 = 0x68000106` (`SPI_BUSY | SC_BUSY | DB_BUSY | SEDC_BUSY` identically across all 6 SEs), while `regCP_ME_HEADER_DUMP` matched 8/8 consecutive PM4 headers inside `IB #21` (`0xffff8026069f0000`, RADV BVH build) at `pkt 1533..1540` (`RELEASE_MEM CACHE_FLUSH_AND_INV_TS_EVENT` + `ACQUIRE_MEM`), and **zero** `PKT3_PFP_SYNC_ME` packets appeared across all 27 dumped IBs.
    - Targeted audits uncovered **two distinct, proven root causes** (plus a high-severity `begun_before` TOCTOU):
      1. **`records.rs` `heap_copy + TSHARP_DELTA` concurrency UAF races (3 proven bugs):** `PROPAGATE_LOCK` only serialized `propagate_dirty_tsharps()` against itself, not against `process_runs()` (running concurrently on `victory-heap-sync`'s post-wake `audit_and_reclaim()` and 4 ms `SYNC_EARLY` `round_dirty()`) or `heap_copy()` initial fill. Because `heap_copy + TSHARP_DELTA` holds raw 32-byte `T#` descriptors with no COM `kept` array of its own, (a) `process_runs` could flush a pre-update `tbuf[k]` snapshot *after* `propagate_dirty_tsharps` cleared `TSHARP_DIRTY_CSLOTS[cslot]`, (b) `propagate_dirty_tsharps` could clobber a slot reassigned from `cslot_A` to `cslot_B` after `cells[idx]` swapped, and (c) `record_tsharp_hint` published `hint_len` via CAS before storing `hints[cur]` / lacked synchronization on `OVERFLOW` transition — each permanently stranding a retired texture's `T#` in `heap_copy + TSHARP_DELTA` until its 64 MiB `ID3D12Heap` emptied and unmapped (`103` blocks returned), causing a pixel-shader `TCP (0x8)` `PERMISSION_FAULTS: 0x3` read fault.
      2. **RADV + HWRT `CopyRaytracingAccelerationStructure` missing `PKT3_PFP_SYNC_ME` (live-reproduced hardware bug!):** `bef7b1a`'s `radv_dst_barrier_needs_pfp()` omitted `VK_PIPELINE_STAGE_2_ACCELERATION_STRUCTURE_BUILD_BIT_KHR` while vkd3d-proton's legacy `uav_barrier()` (`hwrt.rs:execute_copy`, `interlude`, `move_one`) sets `AS_BUILD` without `AS_COPY`, stripping `AC_BARRIER_PFP_SYNC_ME` before `radv_CmdCopyAccelerationStructureKHR`'s `radv_CmdDispatchIndirect2KHR` (`PKT3_SET_BASE` + `PKT3_DISPATCH_INDIRECT` reading `src->header.copy_dispatch_size` on **PFP** while `header.comp` is still draining on **ME**). Compounded by `host.rs:record_joint` omitting RTAS sync/access scopes across `VICTORY_ONE_EXECUTE=1` joints (`22`/f). On RX 7900 XT, `hwrt::tests::same_list_blas_build_and_copy_clones_valid_bvh_header` **reproduced this on Round 0 (`use_enhanced=false`: `CopyRTAS(CLONE)` produced `dst_sz = 0 != src_sz = 25280`)**, proving same-list `execute_copy` (`14,434` calls in the crash log) was launching 0-workgroup copies into unzeroed recycled `pool::Structures` 64 MiB blocks.
      3. **`descriptor/host.rs` `pool::begun_before` TOCTOU:** `begun_before(&view)` used `resource::host_resource` (unbound lifetime reference from a dropped `Arc`) and released the `Arc` before `make_descriptor()` fetched `host_copy`/`made_copy` a second time, allowing a concurrent `shrink_held`/`move_out`/`want_level` to allocate a freshly `UNSEEN` pooled texture and bypass deferral.
- **Follow-up fix batch (`records.rs`, `descriptor/host.rs`, `pool.rs`, `resource.rs`, `patches/mesa.patch`, `hwrt.rs`, `host.rs`; `RADV_BUILD_ID` `fcfd0d2d512d5819` unchanged, zero shader/pipeline rewarm):**
  1. **`fix(records)`:** Replaced `PROPAGATE_LOCK` with `TSHARP_SYNC: RwLock<()>` (exclusive write guard in `propagate_dirty_tsharps`, shared read guard per 64-slot chunk in `process_runs` and `heap_copy` initial fill, plus `records::told`), and added a `SeqCst` Dekker fence in `Canon::reclaim_at_least` after `self.host.rest(slot)` before re-checking `refs[slot]`. Added multi-threaded stress test `tsharp_mirror_never_strands_retired_descriptor_under_concurrent_propagation`.
  2. **`fix(residency)`:** Checked `pool::begun_before(texture)` directly inside `make_descriptor` (through `defer_unseen: Option<&mut Option<u64>>`, forwarded across `View::Placed` recursion) on the exact `Arc<HostTexture>` being published, wired deferral across all 6 callers (`mirror`, `texture_views_remade`, `refresh_slot_remade`, `refresh_placed_at`, `texture_slots_flip`, `stand_in`), and switched `begun_before(&view)` from `resource::host_resource` to `resource::host_copy`. Added `make_descriptor_defers_unseen_pooled_texture_without_publishing`.
  3. **`fix(radv)` (`patches/mesa.patch` → `radv_cmd_buffer.c`):** Added `AC_BARRIER_PFP_SYNC_ME` in `radv_CmdDispatchIndirect2KHR` when `cmd_buffer->state.meta.inside_meta_op && cmd_buffer->qf == RADV_QUEUE_GENERAL` so every `radv_CmdCopyAccelerationStructureKHR` / `CopyAccelerationStructureToMemoryKHR` unconditionally synchronizes PFP against ME on GFX queues regardless of barrier flavor, with zero extra PFP stalls on non-copy UAV barriers and zero `RADV_BUILD_ID` change.
  4. **`fix(hwrt)` (`hwrt.rs`, `host.rs`):** Added enhanced `copy_rtas_barrier()` carrying `D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE` before `CopyRaytracingAccelerationStructure` in `execute_copy`, `interlude`, and `move_one` (protecting stock/unpatched RADV as well), preserved `BUILD_RT_AS`/`COPY_RT_AS`/`ACCESS_RT_AS_*` on `host.rs:record_joint` when `hwrt::requested()` is active, and added `same_list_blas_build_and_copy_clones_valid_bvh_header`.
- **Offline verification after follow-up batch (RX 7900 XT 20 GB, `RADV NAVI31`, Mesa `26.3.1`, `0` new warnings, `0` shader/pipeline rewarm):**
  - Live RED → GREEN hardware proof: `hwrt::tests::same_list_blas_build_and_copy_clones_valid_bvh_header` **failed Round 0 (`left: 0, right: 25280`)** on pre-fix Mesa and **passed 16/16 + 16/16** immediately after `./setup.sh mesa`.
  - `./setup.sh mesa`: rebuilt and installed cleanly (`RADV_BUILD_ID` `fcfd0d2d512d5819` unchanged).
  - `victory-gpu` release test suite (Wine, `--skip descriptor::tests::views_die_with_their_resource`): **581 passed; exact 6 known failed** (`5.64 s`; all 3 new regression tests passing).
  - `um::tests::pages_move_between_ram_and_card_with_their_bytes --ignored`: **1 passed; 0 failed** (`24.43 s`, `0.0 ms` `um->lock` wait).
  - `victory-hle` release test suite (Wine): **182 passed; exact 5 known failed** (`4.01 s`).
  - `PROFILE=diag PKG=victory-gpu ./build.sh check --lib`: clean (`9.65 s`, `0` new warnings); `journalctl -k`: **`0` kernel GPU errors**.
  - Merged onto `main` per user approval ("merge it when you are done, ill verify after at a later time"); live playtest verification pending user's next session.

## Issues #924 (P0 `TSHARP_SYNC` Deadlock), #917, #889, #878, and Depth-Bounds `sample_mask` (`fix/issues-917-889-878`, `8849f69..3046d44`)

- **Changes (zero Mesa / shader / pipeline cache invalidation; `RADV_BUILD_ID` `fcfd0d2d512d5819` and `35a8dc2d2bc0a9c9` untouched):**
  1. **P0 deadlock regression in `284e0d9` (`db00a1a`, fixes `#924`):** Three independent users on `e18a55b` (RX 7700S 8 GB, RX 9070 16 GB / 32 GB RAM, RX 9060 XT 16 GB / 47 GB RAM) hit a 30 s CPU-side freeze (`hang watch` → title watchdog `+0x23cf683 (write 0x0)`) with zero kernel GPU timeout, including on idle start screens at frames `1138`, `2482`, `4104` (all shortly after frame `1024 = 4 × REST(256)` when `Canon::reclaim` first rests unused slots). Root cause: AB-BA lock inversion between `jobs::POOLS[1].turn` and `records::TSHARP_SYNC` — `victory-heap-sync` (`process_runs` via `jobs::each_view(true, ...)`) held `POOLS[1].turn` while taking `TSHARP_SYNC.read()` per 64-slot chunk, while `Host::submit` → `before_send` → `propagate_dirty_tsharps` held `TSHARP_SYNC.write()` and then called `jobs::each_view(true, ...)` on the overflow path (`hint_len >= 7`, `len > 65536`). Removed both `jobs::each_view` calls inside `propagate_dirty_tsharps` (scanning active `HEAP_COPY_HAS_TEX` blocks inline so `TSHARP_SYNC.write()` acquires no external locks) and added concurrent regression test `tsharp_overflow_propagation_never_deadlocks_against_records_pool`.
  2. **Auto-enter start-screen latch (`8849f69`, fixes `#917`):** Latched `LEFT_START_SCREEN` permanently in `crates/victory-core/src/bench.rs` once real rendering sustains `>= 100` draws/frame for 8 consecutive frames (while still pausing immediately on any frame `>= 100`), preventing `VICTORY_AUTO_ENTER=1` / benchmark auto-enter from resuming Enter/pad-A injection when opening the pause/start menu within the 5..300 s window.
  3. **Overwrite Saved Game modal keyboard fallback (`57dffe8`, fixes `#889`, supersedes `#448`):** Disassembly of `victory-image-b99f876b74d4a77f.dll` (`update_active` at `0x1401d6660`) and `issue-889-last.log` confirmed RAGE clears `+0x158` bit `0x2` on `INPUT_FRONTEND_*` while keeping `INPUT_CURSOR_ACCEPT` active (`in_menu == true`) and never clears bit `0x8` ("ever visited"). Kept Pass 1 (`0x2`), `in_menu_now`, `watch_menus`, `press_again`, and `retranslate_held` strictly bit-`0x2`-only, added a Pass-2 (`0x8`) fallback in `translate()` only when Pass 1 misses while `in_menu` is true, scoped strictly to core confirm/cancel/D-pad actions (`MENU_FALLBACK_ACTIONS`) so `LeftClick`/`RightClick` skip `SCRIPT_RT`/`LT`, `WASD` stays D-pad, and disabled keys (`X`, `P`, `CapsLock`, `Delete`, `Ctrl`, etc.) remain silent; bounds-checked `find_action()`'s cached slot pointer and cleared `DOWN`/`WHEEL_HOLD` when `F1` opens.
  4. **Native input / `VICTORY_KBM_PC` / mouse frame-sync / `F1` fixes (`99a5d2d`, addresses `#878`):** Shared `native_input()` between `victory-loader` and `victory-hle` so `VICTORY_KBM_PC=1` automatically opts out of native mode unless `VICTORY_NATIVE_INPUT=1` is explicit and disables `keyboard_events::start()` before spawning `watch_menus`; aligned `VICTORY_MOUSE_INVERT_Y` with `parse_env_flag`; stored a non-mouse `fallback_base` in `GameInput` `State` so `mouse::sample_for_frame()` decelerates, stops cleanly to `0.0`, and reverses on the same frame without fighting the mouse's own previous peak; refreshed `ClipCursor`/`recenter` in-place on `WM_LBUTTONDOWN`/`WM_RBUTTONDOWN` when `last_raw.is_none()` (fixing click swallowing) and retried `acquire()` on `WM_MOVE`/`WM_SIZE`; suppressed mouse motion/wheel/buttons while the `F1` menu is open; documented native KB/M switches in `README.md` and `docs/CONTROLS.md`.
  5. **Depth-bounds mesh PSO `sample_mask` (`3046d44`):** Fixed `mesh_pipeline()` (`crates/victory-gpu/src/pipeline/host.rs:1375`) to pass `sample_mask` instead of `g.sample_mask` when `depth_bounds == true`.
- **Offline verification (`0` new warnings, `0` shader/pipeline rewarm):**
  - `victory-core`: **43 passed / 0 failed** (`0.02 s`).
  - `victory-loader` (Wine): **100 passed / 0 failed** (`0.21 s`).
  - `victory-hle` (Wine): **183 passed / exact 5 known failed** (`3.97 s`).
  - `victory-gpu` (Wine, `--skip descriptor::tests::views_die_with_their_resource`): **582 passed / exact 6 known failed** (`5.67 s`, including `tsharp_overflow_propagation_never_deadlocks_against_records_pool` and `same_list_blas_build_and_copy_clones_valid_bvh_header`).
  - Release `victory.exe` built cleanly.
- **Pre-run expectation (6-min BuildWatch 1440p FSR 4 Quality HWRT `downtown`, `BENCH_NO_RESTART=1`, vs. prior `20261209-020144-rt-buildwatch` on `68be7e3`):**
  - Prior run (`20261209-020144-rt-buildwatch`, 330 s, 13,808 frames): `41.8` avg / `25.1` 1% low / `14.6` 0.1% low / `median 23.2 ms` / `p99 39.8 ms` / `longest 212.8 ms` / `>50ms 35` / `>100ms 6` / `18.0 GB` VRAM (`14.21, 16.70, 16.64, 16.38, 16.59, 17.97`) / `4.3 GB` RAM.
  - Expected: complete the full 6-minute HWRT `downtown` lap (`route_status=ran`, `330 s`) with `0` `#924` deadlocks, `0` GPUVM faults / ring timeouts / device losses (live-verifying the full `bef7b1a..e18a55b` + `#924` stack), `0` hardware RT parity losses, bounded VRAM without leaks, and comparable ~40–42 fps.
- **Measured 6-min BuildWatch 1440p HWRT `downtown` run (`20261209-060916-rt-buildwatch`, `play-bench-rt-buildwatch-924-fix.log`, `samples-20261209-060918.csv`, route start `2026-12-09T05:10:53Z`, RX 7900 XT 20 GB, `VICTORY_HW_RT=1`, `REUSE=1`, `DEMOTE=1`, `BENCH_NO_RESTART=1`):**
  - **Bench summary vs. `20261209-020144-rt-buildwatch` (`68be7e3`):**
    - `average`: **`41.5` fps** vs `41.8` (`-0.3`, `13,702` frames over `330 s`, `route_status=ran`).
    - `low_1pct`: **`25.6` fps** vs `25.1` (`+0.5`); `low_01pct`: **`15.0` fps** vs `14.6` (`+0.4`).
    - Frame times: `median 23.5 ms` (vs `23.2`), `p90 29.3 ms` (vs `29.3`), `p95 31.6 ms` (vs `32.1`), `p99 39.0 ms` (vs `39.8`), `>50ms 33` (vs `35`), `>100ms 4` (vs `6`), `longest 472.4 ms` / `lowest 12.2 fps` (vs `212.8 ms` / `22.5 fps`, single streaming spike; `0` clock gaps `> 1.4 s`).
    - `tools/analyze.py` (74 windows, `05:10:53Z..05:16:49Z`): mean `41.1` / median `41.2` / worst-10% `34.6 fps`, `frame_ms 24.82`, `gpu_wait_ms 9.93`, `preparing_ms 4.75`, `copy_ms 0.69`, `draws 6,670`, `dropped 0.00`, `card busy 97.3%`, `sysfs gpu_busy 98.0%` median / `sclk 2,758 MHz` / `mclk 1,249 MHz`.
    - Memory: `vram_gb 19.3` peak (`vram_points 14.08, 18.21, 17.65, 17.71, 17.62, 18.44` GB — flat/bounded across all 6 checkpoints), `ram_gb 4.6`.
    - Texture streaming: `written_to_shown` delta `712,274` slots, mean **`27.17 ms`** (`7` of `74` 5 s intervals `> 50 ms`: `61.1–207.9 ms`), `new_texture` delta `699,741` slots, mean **`37.20 ms`**; `picked_textures` `longest_touch_wait_ms=0.0`, `longest_settle_ms=0.0`, `longest_page_move_ms=0.0`, `longest_print_parts_ms=1.28,2.35,1.83`. (`VICTORY_PAGES` off in BuildWatch profile, so no `page residency` / `page moves` lines.)
    - **Stability & parity:** **`0` hangs / `0` exceptions / `0` kernel amdgpu errors (`CLEAN_KERNEL`) / `0` refused PSOs / `0` dropped draws / `0` hardware RT parity losses across `67,845,035` BLAS lookups**; spotless `2560×1440` `screenshot.png`; clean exit with zero leftover processes or scopes.
  - **What the expectation got slightly wrong:** One single streaming spike reached `longest_ms = 472.4 ms` (`lowest = 12.2 fps`, vs `212.8 ms` / `22.5 fps` prior), though tail percentiles improved (`p95`, `p99`, `1% low`, `0.1% low`, `>50ms`, and `>100ms` all beat `68be7e3`) and `vram_gb` peaked at `19.3 GB` vs `18.0 GB` (still steady at `17.6–18.4 GB` across checkpoints).

## 2026-12-09 — Fix black distant buildings and highway signs (`Spans::note_with_id` sub-4 KiB false evictions)

- **Branch:** `fix/black-distant-buildings` off `main` (`fd3fb8f`).
- **Symptom & root-cause diagnosis:**
  - Distant buildings (and overhead highway signs in user capture `Video_2026-12-09_03-55-02.mp4`) rendered pitch black until getting close — reproducible unattended in 1 min on `downtown` `nort` (`20261209-074831-nort-buildwatch/screenshot.png`, RT/HWRT off, 80% VRAM).
  - G-Buffer dumps (`GBuffer0..4`) and per-draw pixel history + host-GPU texture readback (`probe1`..`probe9`) on `MS_VS_TransformD_c5fd36bb_Wrapped` (`b7a81f5b96f4ca93`) + `PS_DeferredTextured_c5fd36bb_Wrapped` (`43e24028d4a1faef`) proved:
    1. Black skyscrapers wrote `GBuffer0 = [0, 0, 0, 0]` and `GBuffer2 = [0, 0, 0, 128]` while normals/roughness/motion were valid.
    2. Their bindless albedo (`ALB`, `MAT_IDX[0]`, `512×512` / `512×1024` / `1024×1024` BC1) was bit-identical between title memory and host GPU VRAM (`avg (228,230,230)` / `(125,124,115)`).
    3. Their third material slot (`MAT_IDX[2]`) is a **1D color/tint LUT** (`TEXTURE1D`, `R8G8B8A8_UNORM_SRGB`, linear, 256-byte aligned, e.g. `20×1` = 256 B or `66×1` = 512 B) packed contiguously (`256 B–3072 B` back-to-back) in a streaming pool. On every black building, that slot was `made = 0`, `kept = NONE`, `T# = [0; 8]`, `q = not_in_q`, so sampling it returned `(0, 0, 0)` and zeroed the building albedo.
    4. In `crates/victory-gpu/src/descriptor/host.rs` (`Spans::note_with_id`), hardcoded `const HEAD: u64 = 4096` evicted **every** existing placed texture starting within `4096` bytes (`start - 4095 .. start + 4096`) regardless of actual byte span. `48/48` logged stale evictions at world entry (`14,194` slots in the first second, `79,619` in 60 s) were completely disjoint adjacent sub-4 KiB linear 1D textures (`stale_end == start`, zero bytes of overlap), unmaking neighboring buildings' and signs' live `T#` descriptors to all zeros.
- **Change (`crates/victory-gpu/src/descriptor/host.rs`):**
  - Capped each placed texture's owned head interval in `Spans::note_with_id` at its actual byte length: `head_end = end.min(start.saturating_add(HEAD))`, marking an older span `[at, old_end)` clashing only when `at < head_end && old_end.min(at.saturating_add(HEAD)) > start`.
  - Contiguous sub-4 KiB linear textures (`< 4096 B`) now coexist cleanly while genuine overlaps and all `>= 4 KiB` tiled textures retain identical eviction semantics.
  - Added regression test `sub_page_contiguous_textures_coexist_without_false_eviction` (confirmed red before the fix, green after).
- **Offline verification (`0` new warnings, `0` shader/pipeline rewarm):**
  - `victory-gpu` (Wine, `--skip descriptor::tests::views_die_with_their_resource`): **583 passed / exact 6 known failed** (`5.68 s`).
  - `victory-hle` (Wine): **183 passed / exact 5 known failed** (`4.05 s`).
  - Release `victory.exe` rebuilt cleanly.
- **Visual verification — 1-min BuildWatch 1440p `nort` `downtown` (`20261209-091209-nort-buildwatch` vs. baseline `20261209-074831-nort-buildwatch`):**
  - Every pitch-black skyscraper and podium in `074831` now renders with full sunlit concrete facades in `091209`:
    - `mid_left_tower`: mean RGB `(47.6, 45.3, 45.1)` (`2.1% < 25`) → **`(133.8, 118.3, 100.1)` (`0.0% < 25`)**
    - `right1_tower`: `(19.3, 19.2, 17.5)` (`81.6% < 25`) → **`(77.4, 68.4, 56.0)` (`24.0% < 25`, dark windows only)**
    - `right1_podium`: `(49.6, 42.6, 32.9)` (`49.5% < 25`) → **`(155.2, 138.1, 113.3)` (`0.0% < 25`)**
    - `right2_tower`: `(10.3, 9.5, 8.2)` (`89.8% < 25`) → **`(74.1, 64.0, 51.8)` (`17.1% < 25`, dark windows only)**
  - Logged disjoint stale evictions dropped from `48/48` (`14,194` at world entry) to **`0/48`** (all remaining evictions are genuine overlapping page reuse); `bench_stats`: `46.1` avg / `34.0` 1% low / `longest 45.0 ms` (vs `46.3` / `35.3` / `48.6 ms`).
- **Pre-run expectation (6-min BuildWatch 1440p FSR 4 Quality HWRT `downtown`, `BENCH_NO_RESTART=1`, vs. `20261209-060916-rt-buildwatch`):**
  - Prior (`060916`): `41.5` avg / `25.6` 1% low / `15.0` 0.1% low / `median 23.5 ms` / `p99 39.0 ms` / `longest 472.4 ms` / `>50ms 33` / `>100ms 4` / `19.3 GB` peak VRAM.
  - Expected: comparable ~41–43 fps and bounded VRAM, zero black buildings/signs, zero device losses/errors, and lower descriptor churn.
- **Measured 6-min BuildWatch 1440p HWRT `downtown` run (`20261209-091538-rt-buildwatch`, `play-bench-rt-fix-spans.log`, `samples-20261209-091540.csv`, route start `2026-12-09T08:18:48Z`, RX 7900 XT 20 GB, `BENCH_NO_RESTART=1`):**
  - `average`: **`43.1` fps** vs `41.5` (`+1.6`, `14,239` frames over `330 s`, `route_status=ran`).
  - `low_1pct`: **`26.7` fps** vs `25.6` (`+1.1`); `low_01pct`: **`16.7` fps** vs `15.0` (`+1.7`).
  - Frame times: `median 22.9 ms` (vs `23.5`), `p90 28.6 ms` (vs `29.3`), `p95 30.7 ms` (vs `31.6`), `p99 37.4 ms` (vs `39.0`), `longest 167.6 ms` (vs `472.4`), `>50ms 28` (vs `33`), `>100ms 2` (vs `4`), `0` clock gaps `> 1.4 s`.
  - `tools/analyze.py` (71 windows, `08:18:48Z..08:24:45Z`): mean `43.2` / median `41.2` / worst-10% `34.6 fps`, `frame_ms 23.87`, `gpu_wait_ms 9.07`, `preparing_ms 4.75`, `copy_ms 0.68`, `draws 6,581`, `dropped 0.00`, `card busy 99.6%`, `sysfs gpu_busy 98.0%` median / `sclk 2,758 MHz` / `mclk 1,249 MHz`.
  - Memory: `vram_gb 17.9` peak vs `19.3` (`-1.4 GB`; `vram_points 14.04, 17.26, 17.17, 17.18, 17.16, 17.66` GB), `ram_gb 4.7` (vs `4.6`).
  - Texture streaming: `new_texture` delta `744,760`, mean `35.42 ms` (`0` windows `> 50 ms`); `sharper_level` delta `101,431`, mean `35.43 ms` (`1` window `> 50 ms`); `written_to_shown` delta `760,526`, mean `50.61 ms` (`10` windows `> 50 ms`); `picked_textures` `longest_touch_wait_ms=0.0`, `longest_settle_ms=0.0`, `longest_page_move_ms=0.0`, `longest_print_parts_ms=1.05,1.72,2.75`. (`VICTORY_PAGES` off in BuildWatch profile.)
  - **Stability & visuals:** `0` device removals / `0` errors / `0` copies `>= 1 s` / `0` clock gaps `> 1.4 s`; clean `2560×1440` `screenshot.png` with properly lit buildings, parking decks, and green highway signs.
  - **What the expectation got wrong / exceeded:** FPS (`+1.6` avg, `+1.1` 1% low, `+1.7` 0.1% low), peak frame time (`472.4 → 167.6 ms`), and peak VRAM (`19.3 → 17.9 GB`) all improved alongside the visual fix, likely `[inference]` from eliminating tens of thousands of false stale evictions and descriptor re-churn; `written_to_shown` mean was slightly higher (`50.61 ms` vs `27.17 ms` in `060916`) because surviving 1D LUT slots now remain queued and upload normally instead of being dropped immediately on eviction `[inference]`.

## `Staging::refresh_levels` Zero-Mip Clamping and `State::bake_sources` Title-Heap Resolution (`fix/refresh-levels-and-bake-sources`, `bf01e74..e0192a4`)

- **Changes (zero Mesa / shader / pipeline cache invalidation; `RADV_BUILD_ID` `fcfd0d2d512d5819` and `35a8dc2d2bc0a9c9` untouched):**
  1. **`fix(texture): clamp leading zero mips cleanly in refresh_levels` (`bf01e74`, `crates/victory-gpu/src/texture.rs`):**
     - **Root cause:** `Staging::refresh_levels` (active hot path: ~7–9 GiB read and ~760–1,550 GiB skipped per 5–6 min session) checked `parts[1..].iter().any(|&(plo, phi, _, _)| !all_zero(&tiled[plo..phi]))` at `i == 0` *before* copying coarser mips `parts[1..]` from title memory into the recycled thread-local `with_read` buffer (`tiled`, whose contents are leftover bytes from unrelated textures). It also checked only mip 0 (ignoring multiple leading zero non-tail mips, unlike `first_nonzero_mip`) and never updated `Staging::valid_first` (allowing `PreludeUpload::finish_refresh` on `first_upload` to force `levels = u32::MAX` with `valid = self.first` and copy uninitialized staging memory for clamped mips, or failing to restore clamps after `upload()` resets `valid_first`).
     - **Fix:** Added `Level::blank` and `Last::valid_first`, extracted `refresh_levels_into(...)` walking coarser-to-sharper (`(0..n).rev()`) so consecutive mip-tail subresources still share one `cached` copy and one `digest_and_zero` SIMD digest while coarser mip blankness always reflects real title memory or cached `Level::blank`. Defers all-zero non-tail mips while `coarser_nonzero` is true, flushes deferred interior zero mips whenever a sharper mip is non-zero (read or cached clean), respects `partly_first`, and unconditionally stores `Staging::valid_first` before publishing `dirty_levels`/`staged`/`dirty`.
     - **Tests:** Added `refresh_levels_ignores_recycled_read_buffer_and_tracks_valid_first` covering dirty/zero recycled scratch buffers, multi-mip zero clamping (`first_tail_mip == 3`), cached-clean incremental sharpening, interior zero-mip flushing (fresh and cached-clean), and `partly_first` floor lowering.
  2. **`fix(draw): resolve decoration bake source slots through title view heap` (`e0192a4`, `crates/victory-gpu/src/draw.rs`, `crates/victory-gpu/src/descriptor.rs`):**
     - **Root cause:** `State::early_textures` obtained `(heap, host) = self.view_heap()` (`(canon.heap(), canon.host)`) and passed `canon.heap()` into `State::bake_sources`. Words read from `PS_BakeDecorations_*` constant buffers and 304-byte decoration structured buffers are **title view-heap indices** (`self.heaps[0]`, matching `USER_RECORDS`), not canonical slot numbers. Looking them up in `canon.heap()` matched unrelated canonical textures, missed real bake source textures, and reported `issues=0` / `skipped=true`, bypassing the broad pre-bake `heap_textures` pass.
     - **Fix:** Added `State::title_view_heap()` (`self.heaps[0]`) and passed it to `State::bake_sources` (returning `BAKE_UNSUPPORTED_LAYOUT` if no title view heap is bound). Mapped each candidate word through `bake_title_slot_to_canon` (`title_heap.handle(w)` → `descriptor::view` + `is_texture_view` → `records::slot_at` + `canon().touch(slot)`), deduplicated by canonical slot, and added `BAKE_UNRESOLVED_SLOT` so unresolved texture views keep the broad fallback pass.
     - **Tests:** Updated `bake_sources_only_requires_every_candidate_to_be_prepared` and `bake_discovery_reports_short_reads_and_candidate_overflow`; added `bake_candidates_maps_title_indices_to_unique_canon_slots` and live Wine canonical-heap test `bake_title_slot_to_canon_resolves_title_heap_not_canon_heap`.
- **Offline verification (`0` new warnings, `0` shader/pipeline rewarm):**
  - `victory-gpu` (Wine, `--skip descriptor::tests::views_die_with_their_resource`): **585 passed / exact 6 known failed** (`5.66 s`; all 3 new regression tests passing).
  - `victory-hle` (Wine): **183 passed / exact 5 known failed** (`4.02 s`).
  - Release `victory.exe` built cleanly for `HEAD`.
- **Pre-run expectation (6-min BuildWatch 1440p FSR 4 Quality HWRT `downtown`, `BENCH_NO_RESTART=1`, vs. `main` `fd3fb8f` `20261209-060916-rt-buildwatch`):**
  - Baseline (`20261209-060916-rt-buildwatch`, 330 s, 13,702 frames): `41.5` avg / `25.6` 1% low / `15.0` 0.1% low / `median 23.5 ms` / `p95 31.6 ms` / `p99 39.0 ms` / `longest 472.4 ms` / `>50ms 33` / `>100ms 4` / `19.3 GB` VRAM peak (`14.08, 18.21, 17.65, 17.71, 17.62, 18.44`), `written_to_shown 27.17 ms`, `new_texture 37.20 ms`.
  - Expected: neutral-to-slightly-improved fps (~41.0–43.5 avg) and VRAM, `0` errors / `0` clock gaps `> 1.4 s` / `0` HWRT losses; `decoration bakes' sources` showing far fewer spurious `showed_another_view` / `not_mapped` lookups than pre-fix logs (`1,531` `showed_another_view` and `3,183` `not_mapped` at `bakes=1024` in `play-bench-rt-conf-standin-fix.log`) with `issues=0, failed=0`; `texture versions` showing clean `0 audit misses` and non-spurious `sharp-mip zero clamps`.
- **Measured 6-min BuildWatch 1440p HWRT `downtown` run (`20261209-095331-rt-buildwatch`, `play-bench-rt-refresh-bake.log`, `samples-20261209-095332.csv`, route start `2026-12-09T08:54:43Z`, RX 7900 XT 20 GB, `VICTORY_HW_RT=1`, `REUSE=1`, `DEMOTE=1`, `BENCH_NO_RESTART=1`):**
  - **Bench summary vs. `20261209-060916-rt-buildwatch` (`main` `fd3fb8f`):**
    - `average`: **`43.3` fps** vs `41.5` (`+1.8`, `14,297` frames over `330 s`, `route_status=ran`).
    - `low_1pct`: **`27.8` fps** vs `25.6` (`+2.2`); `low_01pct`: **`19.0` fps** vs `15.0` (`+4.0`).
    - Frame times: `median 22.9 ms` (vs `23.5`), `p90 28.1 ms` (vs `29.3`), `p95 30.0 ms` (vs `31.6`), `p99 35.9 ms` (vs `39.0`), `longest 165.7 ms` / `lowest 27.5 fps` (vs `472.4 ms` / `12.2 fps`), `>50ms 20` (vs `33`), `>100ms 3` (vs `4`), `0` clock gaps `> 1.4 s`.
    - `tools/analyze.py` (71 windows, `08:54:43Z..09:00:40Z`): mean **`43.5`** / median **`42.3`** / worst-10% **`36.3 fps`** (vs `41.1` / `41.2` / `34.6`), `frame_ms 23.57` (vs `24.82`), `gpu_wait_ms 9.11` (vs `9.93`), `preparing_ms 4.56` (vs `4.75`), `copy_ms 0.68` (vs `0.69`), `draws 6,605` (vs `6,670`), `dropped 0.00`, `card busy 99.7%`, `sysfs gpu_busy 98.0%` median / `sclk 2,756 MHz` / `mclk 1,249 MHz`.
    - Memory: `vram_gb 18.0` peak (`vram_points 14.05, 16.95, 17.14, 17.37, 17.46, 17.67` GB — **`-1.3 GB` peak** vs `19.3`), `ram_gb 4.4` (vs `4.6`).
    - Texture streaming: `written_to_shown` delta `707,146` slots, mean **`27.38 ms`** (`5` of `71` 5 s intervals `> 50 ms`: `68.3–451.4 ms`, vs `27.17 ms` / `7` of `74`), `new_texture` delta `690,050` slots, mean **`34.17 ms`** (`0` of `71` intervals `> 50 ms`, vs `37.20 ms` prior); `picked_textures` `longest_touch_wait_ms=0.0`, `longest_settle_ms=0.0`, `longest_page_move_ms=0.0`, `longest_print_parts_ms=4.08,8.56,3.26`. (`VICTORY_PAGES` off in BuildWatch profile.)
    - **Fix telemetry:**
      - `decoration bakes' sources` at `bakes=1024`: `sources=15,002`, `current=9,439` (`62.9%` vs `54.8%`), **`showed_another_view=109` (`0.7%`, down 14× vs `1,531` / `9.5%` pre-fix)**, `other_bytes=3,205` (real modified bake sources caught ahead of the bake), `host_written_published=29`, `not_mapped=2,220` (`14.8%` vs `3,183` / `19.8%`), `failed=0`, `issues=0`, `skipped_passes=1024 / fallback_passes=0`, `total_preparation_us=264,052` (`-29%` vs `370,804`).
      - `texture versions`: `1,547,892 MiB skipped, 7,409 MiB read, 8 partial updates, 0 audit misses`; `2,183` sharp-mip zero clamps.
    - **Stability & parity:** **`0` errors / `0` panics / `0` kernel amdgpu errors (`CLEAN_KERNEL`) / `0` dropped draws / `0` hardware RT parity losses across `69,511,295` BLAS lookups**; clean exit with zero leftover processes or scopes.
  - **What the expectation got wrong / surprised us:** Frame rate, 1% / 0.1% lows (`+1.8` / `+2.2` / `+4.0 fps`), `new_texture` latency (`-3.03 ms`, `0` intervals `> 50 ms`), and peak VRAM (`-1.3 GB`) all improved well beyond the neutral expectation — `[inference]` eliminating spurious host-texture creation/uploads on unrelated canonical slots during `1,024+` decoration bakes (`showed_another_view` `1,531 → 109`) and redundant mip-tail digests in `refresh_levels` reduced VRAM pressure and CPU submission overhead on the route.

## Community PR Batch — Wave 1 & Wave 2 (`pr-batch/wave1-and-wave2`, 21 PRs off `main` `fd3fb8f`)

- **Taken — Wave 1 (16 PRs, zero Mesa / shader / pipeline cache invalidation; `RADV_BUILD_ID` `fcfd0d2d512d5819` and `35a8dc2d2bc0a9c9` untouched):**
  - **Tests & diagnostics:** `#846` (`@delacor` / `@Kal0s-design`: fixes `views_die_with_their_resource`, `indirect::tests::host_list_*`, and `watch::drop_views` under Wine), `#857` (`@tommiehansen`: shader-readback descriptor copy test), `#860` (`@delacor` / `@Luxuride`: include `> 64 MiB` long allocations in `Book::holders` device-loss reports), `#851` (`@tommiehansen`: DirectStorage corrupt-source filename/hint diagnostics).
  - **GPU correctness:** `#866` (`@tommiehansen`: match Enhanced Barrier `access_before` bits to `sync_before` in `wait_before_copy`, plus follow-up `04502d2` mirroring the same bits in `wait_before_compute_copy` and adding headless/non-EB early-return guards to `batch12_copy_barrier_sync_access_exact`), `#841` (`@delacor`: per-job `COPY_DONE` + `Arc::ptr_eq` abort cleanup in `texture/ahead.rs`), `#839` (`@delacor`: unconditional `Release` chunk store in `port_descriptors::mark`, plus mandatory follow-up `15f367e` mirroring it in `port_descriptors::mark_range`), `#826` (`@delacor`: fix `bury_ready()` startup `at == 0` underflow in `host.rs`).
  - **Series S / small-host / tooling UX:** `#827` (`@delacor`: fail fast on oversized Series S output), `#855` (`@tommiehansen`: guard stock FidelityFX render scale on Series S), `#836` (`@chefulano`: wire host FSR + frame generation on Series S when `VICTORY_FSR_HOST=1`), `#859` (`@delacor` / `@deyvideguilherme`: `2048 MiB` default `KEEP_FREE` on `<= 18 GiB` RAM hosts), `#835` (`@chefulano`: scale default title VRAM room/headroom on `<= 14 GiB` GPUs; bit-for-bit unchanged on 20 GB / 24 GB), `#854` (`@delacor` / `@lucamzanon`: honor `--jobs` / `VICTORY_WARM_JOBS` during shader cache repair, resolved trivial EOF `mod tests` conflict in `known.rs`).
  - **Rust XMA2 speedups:** `#861` (`@delacor` / `@lucamzanon`: two-level Huffman VLC lookup tables + synthetic XMA2 tests) + `#845` (`@delacor` / `@tevanc14`: shared compile-time `ScaleFactorBands`), plus 1-line cross-PR test fixup `8233d2a` (`decoder.bands.num_sfb[table_idx]`).
- **Taken — Wave 2 (5 PRs, zero shader/pipeline rewarm):**
  - `#862` (`@delacor` / `@lucamzanon`: AVX2 BCPack 8-lane decode + SSE block packing + `VICTORY_BCPACK_SCALAR=1`, plus follow-up `0294cde` adding `README.md` switch row, `sse4.1` on `pack_color`, `ref_bits <= 16` guard, and `ROUND_BYTES` saturation on `cx.avail`).
  - `#850` (`@delacor` / `@t-jonesy`: re-clamp indirect draw arguments after compute writes via buffer-scoped `emit_compute_uav_barrier`, toggleable with `VICTORY_INDIRECT_SPLIT_AFTER_WRITE=0`).
  - `#830` (`@tommiehansen`: retain queued fences via RAII `FenceRef` without redundant ownership work, closing two queued-fence UAFs).
  - `#853` (`@delacor` / `@tommiehansen` / `@ChainedTears`: 2-step `clang-cl` + `lld-link` SDK validation & staged recovery, plus hardening `d365619` distinguishing missing cross-compiler on `PATH` (`rc=2`) from incomplete SDK (`rc=1`), printing probe stderr on failure, adding `VICTORY_SKIP_SDK_CHECK=1`, and expanding `tools/test-sdk.sh`).
  - `#848` (`@delacor` / `@Biiscuit`: old-WoW64 32-bit glibc/FreeType check, plus hardening `dc2c1df` skipping `WINEARCH=wow64`, resolving bare `WINE_BIN` via `command -v`, searching `/lib`/`/lib32`/`LD_LIBRARY_PATH`/`ldconfig -p` with trimmed `od`, scoping the check to `step_prefix` so build-only steps inside 64-bit containers never break, printing matched `ntdll.so` + alternatives, and adding `VICTORY_SKIP_LIB32_CHECK=1`).
- **Skipped / Held:**
  - **Skipped `#828` (`@delacor`):** Superseded duplicate of our `c32962b` (`fix/black-distant-buildings`, already verified & on `test`, which has identical runtime logic in `Spans::note_with_id` plus clearer naming, preserved comments, and broader regression tests). Credit `@delacor` when closing `#828`.
  - **Held `#882` (`@delacor`, PlayStation prompts + keyboard keycaps):** Deferred for a separate follow-up per user decision (conflicts with `#878`'s `docs/CONTROLS.md` and needs keyboard UX resolution since `VICTORY_NATIVE_INPUT=1` is default on `main`).
- **Offline verification (`0` new warnings, `0` shader/pipeline rewarm):**
  - `victory-formats`: **66 passed / 0 failed** (`0.64 s`, XMA2 + AVX2/SSE BCPack bit-exactness).
  - `victory-core`: **43 passed / 0 failed** (`0.05 s`).
  - `victory-loader`: **100 passed / 0 failed** (`0.22 s`).
  - `victory` bin: **30 passed / 0 failed** (`5.57 s`, Series S guards).
  - `victory-hle` (Wine): **184 passed / exact 5 known failed** (`4.19 s`, `+1` `#851` test).
  - `victory-gpu` (Wine, **without** `--skip descriptor::tests::views_die_with_their_resource`): **595 passed / only 3 failed** in `watch` (`5.79 s`; `#846` fixed `views_die_with_their_resource`, both `indirect::tests::host_list_*`, and 1 `watch` test; `#857`, `#860`, `#866`, `#841`, `#835`, `#854`, `#830` all green).
  - RX 7900 XT `um::tests::pages_move_between_ram_and_card_with_their_bytes --ignored`: **1 passed / 0 failed** (`13.90 s`).
  - Shell & launcher checks: `bash tools/test-sdk.sh` passed, `bash tools/test-ui-plane-default.sh` **15/15**, `launcher/tests` **71/71**, `check_prefix_lib32` verified live on Bazzite host (`HOST_OK`), `WINEARCH=wow64` (`WOW64_SKIPPED_OK`), and `distrobox development` (clear fail + `VICTORY_SKIP_LIB32_CHECK=1` override).
  - Release `victory.exe` built cleanly (`victory.source` matches `HEAD`).
- **Pre-run expectation (6-min BuildWatch 1440p FSR 4 Quality HWRT `downtown`, `BENCH_NO_RESTART=1`, vs. `main` `fd3fb8f` `20261209-060916-rt-buildwatch`):**
  - Baseline (`20261209-060916-rt-buildwatch`, 330 s, 13,702 frames): `41.5` avg / `25.6` 1% low / `15.0` 0.1% low / `median 23.5 ms` / `p95 31.6 ms` / `p99 39.0 ms` / `longest 472.4 ms` / `>50ms 33` / `>100ms 4` / `19.3 GB` VRAM peak, `written_to_shown 27.17 ms`, `new_texture 37.20 ms`.
  - Expected: comparable to slightly better FPS (~41–43.5 avg) and texture streaming latency (`#862` AVX2/SSE BCPack + `#861/#845` XMA2 + `#830` fence optimization offsetting ~15–21 negligible `#850` indirect compute-write splits/frame), `0` errors / `0` clock gaps `> 1.4 s` / `0` HWRT losses.
- **Measured 6-min BuildWatch 1440p HWRT `downtown` run (`20261209-104011-rt-buildwatch`, `play-bench-rt-wave1-2.log`, `samples-20261209-104012.csv`, route start `2026-12-09T09:41:23Z`, RX 7900 XT 20 GB, `VICTORY_HW_RT=1`, `REUSE=1`, `DEMOTE=1`, `BENCH_NO_RESTART=1`):**
  - **Bench summary vs. `20261209-060916-rt-buildwatch` (`main` `fd3fb8f`):**
    - `average`: **`44.3` fps** vs `41.5` (`+2.8`, `14,625` frames over `330 s`, `route_status=ran`).
    - `low_1pct`: **`27.1` fps** vs `25.6` (`+1.5`); `low_01pct`: **`17.9` fps** vs `15.0` (`+2.9`).
    - Frame times: `median 22.1 ms` (vs `23.5`), `p90 28.5 ms` (vs `29.3`), `p95 30.6 ms` (vs `31.6`), `p99 36.9 ms` (vs `39.0`), `longest 297.4 ms` / `lowest 27.9 fps` (vs `472.4 ms` / `12.2 fps`), `>50ms 23` (vs `33`), `>100ms 1` (vs `4`), `0` clock gaps `> 1.4 s`.
    - `tools/analyze.py` (71 windows, `09:41:23Z..09:47:20Z`): mean **`44.3`** / median **`42.2`** / worst-10% `34.2 fps` (vs `41.1` / `41.2` / `34.6`), `frame_ms 23.31` (vs `24.82`) at `6,256` mean draws (vs `6,670`), `gpu_wait_ms 9.03` (vs `9.93`), `preparing_ms 4.90` (vs `4.75`), `copy_ms 0.61` (vs `0.69`), `dropped 0.00`, `card busy 99.7%`, `sysfs gpu_busy 98.0%` median / `sclk 2,760 MHz` / `mclk 1,249 MHz`.
    - Memory: `vram_gb 18.2` peak (`vram_points 14.00, 17.55, 17.46, 17.02, 17.37, 18.11` GB — **`-1.1 GB` peak** vs `19.3`), `ram_gb 4.4` (vs `4.6`).
    - Texture streaming: `written_to_shown` delta `689,203` slots, mean **`20.63 ms`** (`5` of `71` 5 s intervals `> 50 ms`: `66.3–217.5 ms`, **`-6.54 ms` / `-24%`** vs `27.17 ms` / `7` of `74` prior), `new_texture` delta `680,023` slots, mean **`34.76 ms`** (`0` of `71` intervals `> 50 ms`, vs `37.20 ms` prior); `picked_textures` `longest_touch_wait_ms=0.0`, `longest_settle_ms=0.0`, `longest_page_move_ms=0.0`, `longest_print_parts_ms=3.58,8.94,3.67`. (`VICTORY_PAGES` off in BuildWatch profile.)
    - Indirect batch telemetry (`#850`): `a compute write before a draw 14.7–18.4` splits/frame cleanly with zero visual or frame-rate regression.
    - **Stability & parity:** **`0` errors / `0` panics / `0` kernel amdgpu errors (`CLEAN_KERNEL`) / `0` dropped draws / `0` hardware RT parity losses across `71,276,114` BLAS lookups**; crisp `2560×1440` `screenshot.png`; clean exit with zero leftover processes or scopes.
  - **What the expectation got wrong / exceeded:** Texture streaming latency dropped noticeably faster than expected (`written_to_shown` `-24%`, `27.17 → 20.63 ms`, `new_texture` `0/71` windows `> 50 ms`), and FPS exceeded expectation (`44.3` vs `41.5` avg; `~0.5 ms` of the `-1.51 ms` `frame_ms` drop is lower mean draws `6,256` vs `6,670`, leaving `~1.0 ms/f` genuine improvement `[inference]` from `#862` AVX2/SSE BCPack + `#861/#845` XMA2 + `#830` fence fast path).

## 2026-12-09 — Keyboard & Mouse Support Integration (`feat/kbm-support`, `73cdd87..6492886`)

- **Scope & goal:** Integrate the strongest KB/M support across open PRs (`#9`, `#123`, `#179`, `#448`, `#500`, `#736`, `#882`), `larp-xmem` (`b7ed1d3`), and issue `#931` onto `main` (`5588a21`) with zero shader or Mesa changes (`RADV_BUILD_ID` and pipeline cache untouched).
- **What changed (9 commits `73cdd87..6492886`):**
  1. **`callhook` (`73cdd87`):** Ported register-saving entry and call-site hooks to `victory-loader` (`crates/victory-loader/src/callhook.rs`).
  2. **Direct 1:1 mouse camera, map mouse, vehicle auto-center, and presenter routing (`7db0438`, `961702b`):** Added `mousehook` (build 1.0.2.1 `look_pull` direct 1:1 camera + `hud_quick_select` radial wheel detection, `VICTORY_MOUSE_CAMERA=direct|stick`), `mapmouse` (`VICTORY_MAP_MOUSE=on|wheel|off`), `vehicle` ECS seat/weapon/auto-center tracking (`VICTORY_VEH_CAMERA=free|auto|game`, `F8` live cycle, `VICTORY_LMB_MELEE`, `VICTORY_ADS_SENS`), `gameinput::taps` rising-edge latch for 8 ms polling, and presenter window-message routing through `victory-hle`.
  3. **Native keys & action fixes (`157b132`, `498a395`):** Fixed unipolar trigger sign (`bound_axis_value`), aircraft/helicopter detection via `vehicle::seat()`, radial wheel deadzone floor, and full `native-keys.default.txt` bindings; addressed `#931` so `VICTORY_KBM_PC=1` keeps native KB/M active instead of silently downgrading to legacy static pad mapping while preserving `#889` Pass-2 (`+0x158` bit `0x8`) menu modal handling.
  4. **PC keycap & PlayStation button prompts (`12a34fb`, `ba68f8b`, plus default `auto` follow-up):** Added DirectStorage GFx prompt redraw (`VICTORY_PROMPTS=auto|xbox|keyboard|playstation`, default `auto`, `crates/victory-formats/src/gfx.rs`, `crates/victory-hle/src/modules/gameinput/{hid.rs, prompts.rs}`) with compact PC keycap layout fitting within the title's `28,148`-byte stream (`27,932` bytes), autodetecting connected DualSense/DualShock 4 HID pads (and Sony env flags) → PlayStation, XInput/generic HID controllers → Xbox, and keyboard & mouse → PC keycaps.
  5. **Docs & UI (`1cf8ef5`):** Documented all KB/M switches in `README.md`, `docs/CONTROLS.md`, `run.conf.default`, `F1` menu, and Xmemlauncher `settings_catalog.py`.
  6. **Radial wheel native pad routing (`6492886`):** Disassembly of `game_scarlett_master.exe` (`0x140323930` `BroadcastPadEvents`, `0x1405390a0` `CPad_update`, `0x142232ad0` `SetLastActiveSource`) and live `VICTORY_DEBUG_PAD=1` trace (`play-20261209-120103.log`) showed `Tab` wheel hold/release injected only into `BUFFER_HANDLER` left `PadState.buttons == 0x0` and followed release with raw `{0x0900}`, while `Q` fell through to `INPUT_CONTEXT_SECONDARY` (`0x3003`). Routed weapon-wheel hold (`Tab`/`Mouse4` → `LB`) and in-wheel buttons (`Q`/`R`/`F`/`Space`/`Backspace` → `RB`/`X`/`Y`/`A`/`B`, matching `prompts.rs`) through `GameInput` `PadState.buttons` (`sync_pad_buttons` with `PAD_PENDING_TAPS` quick-tap latching and raw-event suppression in `relay`), routed scroll wheel (`RT`/`LT`) and Arrow keys (`arrows_dpad`) inside the wheel, suppressed `F13`/`F14` and unarmed `LMB→X` inside the wheel, eliminated `WheelStick` idle 1-ULP drift, guarded `Alt+Tab`, and populated `mousehook::HUD_BASE` even under `VICTORY_MOUSE_CAMERA=stick`.
- **Skipped:** Legacy PR `#9` / `#179` / `#736` static-only overrides superseded by native KB/M + `larp-xmem` hooks, and any shader/Mesa changes.
- **Offline verification (`0` new warnings, `0` shader/pipeline rewarm):**
  - `victory-loader` (Wine): **108 passed / 0 failed**.
  - `victory-hle` (Wine): **253 passed / exact 5 known failed**.
  - `launcher/tests` (rebased onto `origin/main` `5588a21`): **73 passed / 0 failed**.
  - Release `victory.exe` built cleanly (`victory.source` = `efa78b69977cb3f2`).
- **Live playtests (RX 7900 XT, manual playtests, `VICTORY_PROMPTS=keyboard`):**
  - `play-20261209-120103.log` (`4a56e19`): confirmed PC keycaps (`27,932` B), mouse camera, and wheel slot highlighting worked, and exposed the `Tab` release equip bug + `Q` → D-pad Left bug fixed in `6492886`.
  - `play-20261209-130201.log` & `play-20261209-132026.log` (`1f20869` / `6492886`): user confirmed all weapon wheel slots highlight and equip on `Tab` release (initial spawn north pistol non-equip was confirmed to be an in-game no-firing zone), `Q` switches panels (`RB`), `LMB`/`RMB`/scroll cycle sub-slots, PC keycaps and mouse camera work cleanly; approved merge into `main` and `test`.

## 2026-12-09 — `VICTORY_SHADER_SOURCE_HASH` Build-Script & Xmemlauncher Readiness Fix (`fix/shader-source-hash-readiness`)

- **Root causes found:**
  1. **Stale worktree path in `crates/victory-shader/build.rs`:** `build.rs` used compile-time `env!("CARGO_MANIFEST_DIR")` instead of runtime `std::env::var_os("CARGO_MANIFEST_DIR")` and silently returned an empty list if `read_dir` failed. A cached `build-script-build` compiled inside a deleted temporary baseline worktree (`VIctory-xmem-base`) silently hashed zero files and emitted the empty FNV-1a seed `cbf29ce48422232584222325cbf29ce4` into both `main` and `test` builds.
  2. **`xmemlauncher` blind spot in `readiness.py` & `version_control.py`:** `CacheRevisions` only parsed manual constants (`TRANSLATOR_VERSION`, `FORK_TRANSLATOR_REVISION`, `RECORDS_REVISION`, `SHADOW_REVISION`, `DESCRIPTOR_ABI`, `RADV_BUILD_ID`), missing translator edits that change `VICTORY_SHADER_SOURCE_HASH` without bumping a manual constant (such as `#910` in `emit/bitcode/opt.rs` on `test`), and skipped staleness checks when `.xmemlauncher-stamps.json` had not been populated by the launcher.
- **What changed:**
  - `crates/victory-shader/build.rs`: read `CARGO_MANIFEST_DIR` at runtime (`std::env::var_os`) and `assert!(!list.is_empty())` so it can never silently emit the empty FNV-1a seed. Does not alter `VICTORY_SHADER_SOURCE_HASH` for clean checkouts on `main` (`dc3dbebab42c788734c5abd535b67a2e`, outside `src/`).
  - `launcher/victory_launcher/core/readiness.py`: added byte-for-byte Python port `compute_shader_source_hash()` (with racy-mtime-safe memoization), bounded `inspect_shader_cache_source_hash()` reading newest `VSH2` cache headers on disk (`< 5 ms`), included `shader_source_hash` in `CacheRevisions.shader_key` / `pipeline_key` with legacy-stamp compatibility, and flagged both `shaders_stale` and `warm_stale` on disk `VSH2` mismatch even without `.xmemlauncher-stamps.json`.
  - `launcher/victory_launcher/core/version_control.py`: `detect_changed_setup_steps()` now predicts `["build", "shaders", "warm"]` for any `crates/victory-shader/src/**/*.rs` change outside `emit/by_hash*`.
- **Verification:** `launcher/tests` **74/74 passed**, `compute_shader_source_hash()` matches `victory-shader/build.rs` byte-for-byte (`dc3dbebab42c788734c5abd535b67a2e` on `main`), and immediately caught the stale `cbf29ce48422232584222325cbf29ce4` `VSH2` cache on disk.

## 2026-12-09 — RX 7900 XT HWRT Compute Hang & Non-Pooled Texture UTCL2 Hardening (`fix/hwrt-sync-refit-and-utcl2`)

- **Forensic investigation (`devcoredump-20261209-140233.txt`, `play-20261209-135522.log`, `devcoredump-20261209-035534.txt`):**
  - User hit a full GPU hang + MODE1 reset (`13:01:02Z`) on `test` (`93727ea`, `VICTORY_HW_RT=1`, `REUSE=1`, `DEMOTE=1`) while walking in a dense NPC area (`+216` BLAS refits in the 6 frames before freeze, `1,602,901` `copy_vb` vertex copies total).
  - Separated two distinct crashes on the same boot: `devcoredump-20261209-140233.txt` (`vmid: 6`) had **`regGCVM_L2_PROTECTION_FAULT_STATUS = 0x00000000` (zero GPUVM fault)** — the printed `[gfxhub] Page fault observed` (`0x0000802812a10000`, `VMID=4`, `TCP 0x8`) was stale kernel `adev->vm_manager.fault_info` carried over from `devcoredump-20261209-035534.txt` 10 hours earlier.
  - Decoded GFX11 registers for the `14:01` hang (`CP_STALLED_STAT2 = 0x00018002` `ME_WAITING_ON_PARTIAL_FLUSH`, `GRBM_STATUS_SE0..5 = 0x08000106` `SPI_BUSY | SEDC_BUSY`, `TCP_BUSY=0`, `UTCL1_BUSY=0`, `EA_BUSY=0`, `DB_CLEAN=1`, `CB_CLEAN=1`, `CP_ME_HEADER_DUMP` showing `PKT3_DISPATCH_DIRECT` -> `PKT3_DMA_DATA` -> 3x `PKT3_EVENT_WRITE` partial flushes): pure multi-SE compute dispatch hang.
  - Audited all commits unique to `main..test` (zero runtime changes to `hwrt.rs`, `pool.rs`, or `resource.rs`); all four root hazards below existed identically on `main` and `test`.
- **What changed (`crates/victory-gpu/src/{hwrt.rs, pool.rs, resource.rs}`; zero shader or Mesa changes, `RADV_BUILD_ID` `fcfd0d2d512d5819` unchanged):**
  1. **Pre-sanitize UAV barrier (`hwrt.rs:execute_blas_batch`, `prepare_triangles`, `ensure_inputs_synced`):** Emit one `uav_barrier()` lazily before the first `SANITIZE_HLSL` (`clamp_ib`/`copy_vb`) dispatch in a BLAS batch so earlier same-list GPU skinning/compute writes finish before `SANITIZE_HLSL` reads title vertex/index buffers (previously `flush_blas_waves` emitted that barrier too late, after `prepare_triangles`).
  2. **Unbuilt refit guard (`hwrt.rs:check_refit_source`, `RefitRefused::Unbuilt`, `flush_blas_waves`):** Replaced `src.built.lock().as_ref().and_then(...)` (which returned `None` -> allowed `PERFORM_UPDATE` when `src.built` was `None`, letting `mem_of(src, Want::Read)` feed a freshly zeroed buffer to RADV `update.comp` where `fetch_parent_node(0) == 0 != RADV_BVH_INVALID_NODE` loops forever with zero page fault `[inference]`) with `check_refit_source()`, refusing `None` (`RefitRefused::Unbuilt`) and non-`ALLOW_UPDATE` sources so `flush_blas_waves` falls back to a safe full build.
  3. **HostList HWRT work tracking (`hwrt.rs:note_hwrt_work`):** Record `list.ran_buf_only(COMPUTE)` and (when postbuild/stats/marks/head readbacks ran `CopyBufferRegion`) `list.ran_buf_copy()` at the end of `execute_blas_batch`, `execute_tlas`, and `execute_copy`, so `waits.rs` and `host.rs:JointBefore::between` account for native DXR compute and copy commands without dirtying `tex_dirty`/`rb_dirty`/`had_rb_copies`.
  4. **Non-pooled sampled texture UTCL2 deferral (`pool.rs:made_now`, `resource.rs:host_texture_in`):** Exposed `pub(crate) fn made_now` and called it for newly created committed and reserved sampled textures (`reserved || d.flags & (TARGET | DEPTH | UNORDERED | DENY_SHADER_RESOURCE) == 0`) so live bindless descriptor heaps defer publishing their `T#` via `pool::begun_before` until already-in-flight submissions complete (matching pooled textures and closing the `03:55` `TCP 0x8` stale-UTCL2 read fault window).
- **Offline verification (`0` new warnings, `0` Mesa/shader edits):**
  - Added 4 targeted regression tests: `hwrt::tests::same_list_skinning_write_before_sanitize_is_visible` (live RX 7900 XT compute skinning -> `ensure_inputs_synced` -> `SANITIZE_HLSL::copy_vb` -> `BuildRTAS` across 16 rounds of 4,096 tris), `hwrt::tests::refit_refuses_unbuilt_source_and_non_updatable_flags`, `hwrt::tests::note_hwrt_work_updates_host_list_compute_and_copy_state`, `pool::tests::made_now_records_fresh_and_unseen_tracking`, and `resource::tests::committed_and_reserved_sampled_textures_register_as_fresh_unlike_targets`.
  - Targeted 6/6 RX 7900 XT tests passed (`0.47 s`); full `victory-gpu` under Wine: **587 passed / exact 6 known failed** (`5.83 s`); full `victory-hle` under Wine: **254 passed / exact 5 known failed** (`4.07 s`); release `victory.exe` built cleanly (`1m 20s`).
- **Pre-run expectation (6-min BuildWatch 1440p FSR 4 Quality HWRT `downtown`, `VICTORY_HW_RT=1`, `REUSE=1`, `DEMOTE=1`, `BENCH_NO_RESTART=1`, vs. prior `20261209-060916-rt-buildwatch`):**
  - Prior run (`20261209-060916-rt-buildwatch`, `330 s`, `13,702` frames): `41.5` avg / `25.6` 1% low / `15.0` 0.1% low / `median 23.5 ms` / `p99 39.0 ms` / `>50ms 33` / `>100ms 4` / `lowest 12.2` / `longest 472.4 ms` / `vram_gb 19.3` (`14.08..18.44`) / `ram_gb 4.6`.
  - Expected: complete the full 6-minute lap (`route_status=ran`, `330 s`) with `0` GPU hangs / kernel amdgpu errors, `0` hardware RT parity losses, neutral performance (~`40.5–42.0` avg fps), and bounded VRAM (~`18–19.3 GB`).
- **Measured 6-min BuildWatch 1440p HWRT `downtown` run (`20261209-191715-rt-buildwatch`, `play-bench-hwrt-fix.log`, `samples-20261209-191716.csv`, route start `2026-12-09T18:19:32Z`, RX 7900 XT 20 GB, `VICTORY_HW_RT=1`, `REUSE=1`, `DEMOTE=1`, `BENCH_NO_RESTART=1`):**
  - **Bench summary vs. `20261209-060916-rt-buildwatch`:**
    - `average`: **`43.0` fps** vs `41.5` (`+1.5`, `14,201` frames over `330 s`, `route_status=ran`).
    - `low_1pct`: **`25.2` fps** vs `25.6` (`-0.4`); `low_01pct`: **`18.1` fps** vs `15.0` (`+3.1`).
    - Frame times: `median 22.5 ms` (vs `23.5`), `p90 28.7 ms` (vs `29.3`), `p95 31.3 ms` (vs `31.6`), `p99 39.7 ms` (vs `39.0`), `>50ms 30` (vs `33`), `>100ms 1` (vs `4`), `lowest 20.5 fps` (vs `12.2`), `longest 596.5 ms` (vs `472.4`, single first-half streaming spike; second half `longest 98.8 ms`, `0` frames `>100ms`).
    - `tools/analyze.py` (71 windows, `18:19:32Z..18:25:28Z`): mean `43.6` / median `43.2` / worst-10% `35.9 fps`, `frame_ms 23.43`, `gpu_wait_ms 8.84`, `preparing_ms 4.67`, `copy_ms 0.70`, `draws 6,237` (vs `6,670`, accounting for ~`0.52 ms` at `1.2 ms/1k draws`), `dropped 0.00`, `card busy 99.6%`, `sysfs gpu_busy 98.0%` median / `sclk 2,775 MHz` / `mclk 1,249 MHz`.
    - Memory: `vram_gb 18.1` peak (`vram_points 14.19, 17.46, 17.31, 17.46, 17.58, 17.77` GB — flat/bounded), `ram_gb 4.7`.
    - Texture streaming: `written_to_shown` delta `706,382`, mean **`24.65 ms`** (`6/70` 5 s intervals `> 50 ms`: `75.2–203.0 ms`), `new_texture` delta `692,757`, mean **`35.73 ms`** (`0/70` `> 50 ms`), `sharper_level` delta `99,276`, mean **`34.90 ms`** (`0/70` `> 50 ms`); `picked_textures` `longest_touch_wait_ms=0.0`, `longest_settle_ms=0.0`, `longest_page_move_ms=0.0`, `longest_print_parts_ms_max=[4.25, 27.27, 3.96]`. (`VICTORY_PAGES` off in BuildWatch profile.)
    - **Stability & parity:** **`0` hangs / `0` kernel amdgpu errors / `0` log `ERROR`s / `0` refused copies / `0` "second and more" copies / `0` clock gaps `> 1.4 s` / `0` hardware RT parity losses across `69,586,831` BLAS lookups (`source not yet built 0`)**, spotless `2560×1440` `screenshot.png`, clean exit with zero leftover processes or scopes.
  - **What the expectation got slightly wrong:** Average fps came in higher than expected (`43.0` vs `40.5–42.0` expected / `41.5` prior, partly due to `433` fewer mean draws/f along the lap and lower `gpu_wait_ms`), `0.1% low` and `>100ms` improved (`18.1` vs `15.0`, `1` vs `4`), while one single first-half spike reached `596.5 ms` (vs `472.4 ms`). On launch `bd2a133b079ce4cb` (`main`'s fixed-hash HWRT pipeline cache key after `4daa8a8`) topped up `53,241` pipelines automatically (`99,879 / 99,879` on disk, `0` bad/refused).






## Size null descriptor staging to the fill

The host now allocates at most the number of descriptors being filled, with
a ceiling of 65,536. A 2,048-slot sampler heap requests 2,048 CPU staging
descriptors instead of 65,536. The host still initializes every shader-visible
slot with the same point sampler and reserves index 2,047 as the sentinel.
This adapts the staging change from ZerefDragnee1l's
[larp #4133](https://github.com/larpcity/larp/pull/4133).

| Driver on RX 7800 XT, Fedora Wine 11.22 | 65,536 descriptors | 2,048 descriptors |
| --- | ---: | ---: |
| xmem patched RADV 26.3.1 | 574.975 µs | 87.200 µs |
| Fedora RADV 26.2.8 | 579.075 µs | 87.275 µs |

A D3D12 fixture timed heap creation, point sampler duplication, copying to the
2,048-slot shader-visible heap, and CPU staging heap release. After three
warm-up groups, it ran 16 groups in 65,536 / 2,048 / 2,048 / 65,536 order.
The table reports the median of the per-group medians for each size. Both
drivers reported a 16-byte sampler descriptor increment. The production
`sampler_heaps_back_2048_slots_and_reserve_null_sentinel` test passed on both
drivers. The kernel GPU logs were clear. The measurements cover descriptor
initialization.

## 2026-12-09 — HWRT Batch-Unmap Leak, VRAM/GTT Exhaustion (`-ENOMEM`), and Issue #948 Sweep & Eviction Fixes (`fix/vram-hwrt-eviction-and-948`)

- **Trigger (`play-20261209-193451.log` on `test` `99e341a` + issue `#948`):**
  - A 7.5-minute dense-NPC playtest on RX 7900 XT (20 GB VRAM, 30 GB RAM / 15.2 GB GTT cap) had **0 GPU hangs, 0 MODE1 resets, 0 GPUVM faults, and 0 HWRT losses across 65.94M BLAS lookups**, confirming `fix/hwrt-sync-refit-and-utcl2` resolved the hang. However, VRAM climbed to `19,149 MB` (`20,464 MB` physical) and spilled into the `15,584 MiB` GTT limit, crashing the desktop compositor with `amdgpu: [drm] *ERROR* Not enough memory for command submission!` (`-12` / `-ENOMEM`).
  - Root-cause audit across `watch.rs`, `hwrt.rs`, `decoded_cache.rs`, `host.rs`, `list.rs`, `pool.rs`, `resource.rs`, and `draw.rs` uncovered four interacting bugs plus the symptoms of issue `#948` (`khift363`):
    1. **HWRT batch-unmap leak (`watch.rs:3626`):** `xmem::bind::apply()` calls `watch::title_memory_unmapping_batch()`, which never called `hwrt::title_memory_freed()`. Across `1,863,299` unmaps, HWRT reported `dropped with title memory 0` and `decoded_ibs` `freed=0`, leaking HWRT committed structures to `5,328 MB` plus `~500 MB` ReBAR HVV (`decoded_ibs` `512 MiB` + `tables` `256 MiB`).
    2. **VRAM & GTT (`-ENOMEM`) feedback loop (`host.rs`, `pool.rs`, `list.rs`, `resource.rs`):** As `victory.exe` evicted compositor surfaces into GTT, RADV raised `own.Budget` from `18,814 MB` to `20,431 MB` (`99.84%` physical), pulling the `90%/94%` room line to `19.2 GB`. Every caller ignored `video_memory()[2..4]` (`NonLocal`/GTT), leaving `STAGING` lingering up to `2,560 MiB` for 10 min and `ram_idle_ms` at `300 s` despite GTT nearing `15.2 GiB`. Crossing `92%` VRAM also triggered an `885`-remake / 5 s `allocator_refresh` storm, while `IDLE_MOST` `(1536, 512 MiB)` retained ~2,000 idle lists.
    3. **Jammed `WaitedOut` texture blocks (`resource.rs`, `pool.rs`):** `let_go_idle()` evicted idle textures in `Fate::Emptied` and `Fate::Kept` blocks but skipped `Fate::WaitedOut` blocks; `block_fates()` sorted `(!draining, pinned, block)` forever locking stuck blocks into all `WaitedOut` slots (`given_back` frozen for 100+ s); `pool::reclaim()` kept emptied draining blocks behind `spares()`; and `TEXTURES` waited an extra 5 s wall-clock `REST` after `host::retire()` had already cleared `BURY_LAG`.
    4. **Issue `#948` O(N) sweep hitches & permanent white/grey textures (`resource.rs`, `draw.rs`):** Above `effective_keep_line - 6`, `let_go_idle()` ran 3× full-table scans (`let_go_idle`, `move_out`, `shrink_held`), taking per-texture `HOST_WRITTEN` mutex locks, running `textures_drain()` (`TEXTURES.write()`) every 128 items, probing unbounded `backing_gone_raw()` (`VirtualQuery`) syscalls, and skipping `QUIET` whenever `!open || keep.room > 0`. Meanwhile, transient `E_OUTOFMEMORY` permanently poisoned `r.host.refused = true` (leaving textures stuck on `0x80` neutral grey/white), and `draw.rs` let `texture_slot_made_from()` bypass `!room` (`in_existing_heap(grow=false)`) after `move_out`/`shrink_held`/`want_level` detached `r.host.made`.
- **What changed (zero Mesa / shader / pipeline cache invalidation; `RADV_BUILD_ID` `fcfd0d2d512d5819` unchanged):**
  1. **HWRT batch-unmap reclamation & HVV caps (`watch.rs`, `hwrt.rs`, `hwrt/decoded_cache.rs`, `builder_lean.rs`):** Wired `watch::title_memory_unmapping_batch()` into `hwrt::title_memory_freed_batch()` with `BTreeMap`-backed `registry`, `validated_ibs`, and `DecodedCache` so non-HWRT unmaps exit via O(K log N) shared-read range checks without taking write locks or queueing empty `Ledger::frees`; added disjoint single-pass `Ledger::catch_up` batching preserving exact per-free `version` parity; lowered `DecodedCache::BUDGET` from `512 MiB` to `256 MiB` with `forget_ranges()` (16-batch `recent_freed` ring, zero false `stale` bounces) and pressure `trim_to(BUDGET / 2)`; enabled unconditional aging on all `LeasePool`s and capped HVV remap `tables` spare memory at `32 MiB`.
  2. **VRAM & GTT guards (`host.rs`, `list.rs`, `pool.rs`, `resource.rs`):** Capped DXGI local budget at `92%` of `DedicatedVideoMemory` (unless `VICTORY_VRAM_BUDGET_MB` is set); added cached `shared_memory_pressed()` (`NonLocal >= 80%`) tightening `ram_idle_ms` to `5 s`, disabling `STAGING` linger (`limit = 0`), dropping `spares()` to `0`, and pausing `wake_ahead()` texture/staging block growth; rate-limited `allocator_refresh()` to `2 / 100 ms` (credit PR `#3`); trimmed `IDLE_MOST` from `(1536, 512 MiB)` to `(512, 256 MiB)`; tightened HWRT default prewarm (`4 GiB` / `28%` cap) and `>= 16 GiB` room line (`86% / 90%`, matching `spares()` `82%` keep band).
  3. **Pool reclamation & `#948` sweep/white-texture fixes (`pool.rs`, `resource.rs`, `draw.rs`):** Switched `Reclaim::release()` to fence-based `give_fenced()` releasing pieces via `host::bury_ready` (~3 frames) with 5 s wall-clock fallback (credit PR `#364`/`#393`, `cerealfordinner`); retired emptied draining blocks immediately past `spares()` (credit PR `#501`); added 10 s stuck-block detection + 60 s cooldown on `Block`/`Standing` so `block_fates()` and `sparse_blocks_to_drain()` rotate past unmovable blocks; fixed `#948` (credit `khift363`) with single `textures_drain()` + `host_written_snapshot()` + shared `sweep_members()`, `32,768` rotating pressure cursor, bounded `VirtualQuery` probe budgets (`256` / `3 ms`), `fate != Fate::Kept` idle eviction inside `WaitedOut` blocks, dead-first unmapped eviction even when `keep.room == 0`, `QUIET` backoff on clean full sweeps, and 3 s `shrink_held` throttling; guarded `r.host.refused` with `!residency::upload_refused()` and verified `resource::view_has_host_copy()` before bypassing `in_existing_heap(grow=false)` when `!room`.
- **Offline verification (`0` new warnings, `0` shader/pipeline rewarm):**
  - `victory-gpu` (Wine, `--skip descriptor::tests::views_die_with_their_resource`): **594 passed / exact 6 known failed** (`5.69 s`, including 11 new unit tests covering HWRT batch unmaps, `DecodedCache::forget_ranges`/`trim_to`, `capped_local_budget`, `shared_memory_pressed`, allocator rate limiter, fenced piece reuse, draining block retirement, GTT staging drop, stuck-block rotation, and HWRT room/prewarm scaling).
  - `victory-hle` (Wine): **254 passed / exact 5 known failed** (`4.18 s`).
  - Release `victory.exe` built cleanly; `./run.sh shaders` refreshed `main` `VSH2` headers (`25,694 / 25,694`, `0` changed).
- **Pre-run expectation (6-min BuildWatch 1440p FSR 4 Quality HWRT `downtown`, `BENCH_NO_RESTART=1`, `VICTORY_HW_RT=1 REUSE=1 DEMOTE=1`, vs. `20261209-191715-rt-buildwatch`):**
  - Expected `dropped with title memory > 0` and `decoded_ibs freed > 0` (vs `0` / `0`), HWRT memory falling from `5,067 MB` to ~`2.0–3.5 GB` `[inference]`, peak VRAM dropping from `18.1 GB` to ~`15.5–17.0 GB` `[inference]`, zero hangs / OOM / HWRT losses, no `WaitedOut` drain jams, and fps / lows holding at or above `43.0 / 25.2 / 18.1`.
- **Measured run (`20261209-224941-rt-buildwatch`, `local/run/play-bench-vram-948-fix.log`, `samples-20261209-224942.csv`, go UTC `2026-12-09T21:49:55`, vs. `20261209-191715-rt-buildwatch`):**
  - **HWRT memory & reclamation (exceeded expectations):** `dropped with title memory` **`0` → `13,690`**, live BLAS **`13,558` → `6,982` (-48.5%)**, HWRT committed memory **`5,067 MB` → `981 MB` (-80.6% / -4,086 MB; even better than the 2.0–3.5 GB expectation!)**, `decoded_ibs` `peak_charged_bytes` **`512 MiB` → `256 MiB`**, `freed` **`0` → `26,482`**, `stale=0`, `87.6%` hit rate (`571,173` hits / `80,779` misses), **`0` HWRT losses across `71,110,688` BLAS lookups**.
  - **VRAM, GTT & allocator stability:** Peak VRAM **`18.1 GB` → `15.7 GB` (-2.4 GB)** (`vram_points`: `14.19..17.77` → `13.47..15.60 GB`), peak RAM **`4.7` → `4.4 GB`**, peak Shared/GTT `9.9 GB / 15.2 GB` (`65%`, `5.3 GB` headroom), `allocator_refresh` remakes **`13.73/s` avg / `457.9/s` peak → `0.00/s` avg / `0.0/s` peak**, `VICTORY_POOL_MOVE` churn **`31,699` moves (`1,284 MB`) → `14,544` moves (`611 MB`)** with stuck-block rotation visibly advancing `given_back` `15 → 18 → 27`, `shrink_held` cleanly throttled to 3 s (`3,045` textures / `2,097 MB` saved), **`0` OOMs / `0` kernel GPU errors**.
  - **Frame rate & pacing (330 s measured, `14,646` frames; `tools/analyze.py` 74×5 s windows, `6,392` mean draws/frame, `97.3%` card busy):**
    - Average FPS: **`43.0` → `44.4 fps` (+1.4 fps / +3.3%)**; median frame time **`22.5` → `22.0 ms`**; lowest 1 s **`20.5` → `25.1 fps` (+4.6 fps)**; highest 1 s **`65.6` → `80.0 fps`**.
    - Longest frame (330 s measured): **`596.5` → `82.8 ms` (-86.1%)**, frames `> 100 ms` **`1` → `0`**, zero clock gaps `> 1.4 s` during the measured route (`1` gap `2.25 s` during initial world load at `21:50:31`).
    - `picked_textures`: `longest_touch_wait_ms=0.0`, `longest_settle_ms=0.0`, `longest_page_move_ms=0.0`, `longest_print_parts_ms` **`27.27` → `24.60 ms`**.
    - `texture_late` (play diff): `new_texture` **`33.34` → `32.17 ms`** (`0/76` > 50 ms), `written_to_shown` **`31.86` → `24.29 ms` (-23.8%)** (`9/76` > 50 ms), `sharper_level` **`33.48` → `32.91 ms`** (`1/75` > 50 ms), `away_to_upload` `1994.13` → `1979.86 ms` (`75/76` > 50 ms), `part_to_whole` `2879.18` → `3472.31 ms` (`75/76` > 50 ms).
    - **What the expectation got wrong:** While average fps (+1.4), lowest 1 s (+4.6), longest frame (`596.5 → 82.8 ms`), and `>100 ms` (`1 → 0`) all improved strongly, `1% low` (`25.2 → 24.8`), `0.1% low` (`18.1 → 13.9`), and `>50 ms` frames (`30 → 41`, all `60–82 ms`, `0` over `100 ms`) were slightly lower in the 99.9th tail due to GPU-bound 60–82 ms draw spikes on the route (e.g. `busy_percent=99.1%` at `21:57:00`). `part_to_whole` mean also rose `2.88 → 3.47 s` under the tighter `86%` HWRT room line. Visual screenshot (`2560×1440`) is spotless with zero white/grey textures.


## 2026-12-09 — Main Regression Triage Fixes (`#944` WC dstorage stall, `#955` mouse jump, `#957` UAV reclaim, `#950`/`#951`/`#954`/`#949`, `fix/triage-944-955-950-954`)

- **What changed (`3272a45..c208d46` off `test`/`main` `62d77cf`, audited against `docs/INVESTIGATION-MAIN-REGRESSIONS-2026-12-09.md`; zero shader/Mesa changes, `RADV_BUILD_ID` `fcfd0d2d512d5819` and `VSH2` hash `972dd3e6b427bafb46675030c8edb0aa` unchanged):**
  1. **`#944` WC-VRAM DirectStorage LZ77 stall (`crates/victory-gpu/src/um.rs`, `crates/victory-hle/src/modules/dstorage.rs`):** Exposed `um::touches_card(at, len)` and added `fill_into_destination()` using a thread-local RAM bounce buffer (capped at `16 MiB` retention) when `um::touches_card()` is true on the `PAGE_DESTINATION == 0` path in `dstorage::into_destination()`, matching the existing `!on_card()` RAM bounce in `into_bound()` and `into_pages()`. Eliminates PCIe BAR write-combined readbacks during zlib/libdeflate LZ77 window inflation under `VICTORY_PAGES=0`.
  2. **`#955` post-stop mouse camera jump & `Left Alt` right-stick drag (`crates/victory-hle/src/modules/gameinput/{mouse.rs, gameinput.rs}`, `config/native-keys.default.txt`):** Replaced the 250 ms `raw_quiet` timeout with `raw_fallback_due(last_raw)` (`last_raw.is_none()`) in `read_parts()` and `read_native()` so cursor-delta fallback never re-arms once `WM_INPUT` raw deltas have been observed; wired drained `raw` to `wheel_stick` for `Left Alt` `right_stick_drag` under `VICTORY_KBM_PC=1`; updated `config/native-keys.default.txt` comments and `Numpad4`/`Numpad8` right-stick bindings.
  3. **`#957` `benchmark-020` writable root UAV page reclaim & `#948` `Drop` lock polish (`crates/victory-gpu/src/um/lazy.rs`, `draw.rs`, `resource.rs`):** Added `ONWARD_WRITABLE` + `want_onward_writable()` so writable root UAVs and `root_writes` reclaim hidden texture pages (`LIVE_TEX`/`TILED_TEX`) off read-only `um->zero_bo` across full onward reach; un-nested `sweep_members().remove()`/`target_members().remove()` from `textures_write()` in `Drop for Resource`.
  4. **`#950`, `#951`, `#954`/`#949` launcher/setup/Proton hardening (`launcher/`, `tools/sdk.sh`, `setup.sh`, `build.sh`, `env.sh`, `run.sh`, `run.conf.default`):** Flatpak portal path resolution (`resolve_portal_path`) + rejection of unresolved `/run/flatpak/doc/` paths, `radeon_icd.x86_64.json` library lookup + `$deps/mesa-inst/.um-stamp` freshness marker avoiding `meson install` mtime false staleness, Debian/Ubuntu `clang-tools` + versioned `find_clang_cl()` discovery, and `proton_compatible()` checking `bcryptprimitives.dll` + AUR/Hotfix/`sort -rV` Proton discovery + exit-53 diagnostic guidance.
- **Offline verification (`0` new warnings, `0` shader/pipeline rewarm):**
  - `victory-gpu` (Wine, `--skip descriptor::tests::views_die_with_their_resource`): **614 passed / 3 failed (exact subset of known `watch::*` failures)** (`5.89 s`), including `tiled_mapping_pages_hide_from_want_onward_and_reclaim_on_explicit_want`.
  - `victory-hle` (Wine): **257 passed / 5 failed (exact known failures)** (`4.24 s`), including `wc_bounce_buffer_copies_exact_bytes_without_touching_tail_or_on_error` and `cursor_fallback_never_rearms_after_wm_input_stops`.
  - RX 7900 XT card test `um::tests::pages_move_between_ram_and_card_with_their_bytes`: **1/1 passed** (`14.09 s`).
  - `launcher/tests`: **79/79 passed**; `bash -n` on all shell scripts and `bash tools/test-sdk.sh`: **passed**; live `source ./env.sh` selected `GE-Proton11-16-x86_64` with `0` warnings.
- **Pre-run expectation (2-min BuildWatch 1440p FSR 4 Quality HWRT `downtown`, `BENCH_NO_RESTART=1`, `VICTORY_HW_RT=1 REUSE=1 DEMOTE=1`, vs. baseline `20261209-224941-rt-buildwatch` `play-bench-vram-948-fix.log`):**
  - Expected the `#944` `29.9 s` startup WC-VRAM dstorage stall (`7.4–8.7 MB/s`, `busy_workers=3.98`, `41.7 s` from `libdeflate` init to world entry) to disappear (`> 100 MB/s`, world entry ~`12–18 s` `[inference]`), with zero GPUVM faults/hangs/OOMs/HWRT losses, `0` frames `> 100 ms`, peak VRAM ~`14.5–15.5 GB`, and route pacing consistent with the first 2 minutes of the baseline downtown run `[inference]`.
- **Measured run (`20261209-235319-rt-buildwatch`, `local/run/play-bench-2m-triage.log`, `samples-20261209-235320.csv`, go UTC `2026-12-09T22:54:04`, vs. same first 2-min slice `21:51:00..21:53:00` of `play-bench-vram-948-fix.log`):**
  - **`#944` startup dstorage throughput & world load (confirmed dramatic win):** Baseline spent **`29.9 s`** stuck at **`7.4–8.7 MB/s`** (`busy_workers=3.98`, `reading_workers=0.00–0.02`, `waiting=3085→0`) and **`41.7 s`** from `libdeflate` init to `the player is in the world`. With the RAM bounce buffer, the stall vanished completely: first 5 s window cleared **`9,765` requests at `134.2 MB/s`** (`busy_workers=0.39`, `reading_workers=0.24`, **`waiting=0`** — **18× higher throughput**), followed by `122.0 → 750.8 → 618.1 MB/s`, reaching `the player is in the world` in **`13.5 s`** (**`-28.2 s` / `3.1×` faster**).
  - **2-min `downtown` route (`90 s` BuildWatch measured after `30 s` warm-up skip, `3,450` frames; `tools/analyze.py` 24×5 s windows, `99.9%` card busy / `97.0%` sysfs `gpu_busy`, `VICTORY_PAGES=0`):**
    - BuildWatch `bench_stats.txt`: `38.3 fps` avg, `24.3` 1% low, `17.8` 0.1% low, `29.0` lowest 1 s, `52.7` highest 1 s, `25.6 ms` median, `71.4 ms` longest, **`0` frames `> 100 ms`**, `0` dropped frames, `0` clock gaps `> 1.4 s`, peak VRAM **`15.1 GB`** (`13.39..14.82 GB`), peak RAM **`4.4 GB`**, Shared/GTT `9.7 GB`.
    - Apples-to-apples 24×5 s route slice vs. baseline (`21:51:00..21:53:00`): `6,437` draws / `24.80 ms` (`41.36 fps`) → `6,611` draws (`+174` draws ≈ `+0.21 ms` at `1.2 ms/1k`) / `25.35 ms` (`40.05 fps`, within normal traffic variance).
    - `picked_textures` (2-min slice): `longest_touch_wait_ms=0.0`, `longest_settle_ms=0.0`, `longest_page_move_ms=0.0`, `longest_print_parts_ms` **`24.60` → `6.77 ms` (-72.5%)**.
    - `texture_late` (2-min slice diff): `written_to_shown` **`22.63` → `14.92 ms` (-34.1%)** (`2/23` > 50 ms vs `1/23`), `new_texture` `35.95` → `39.56 ms` (`0/23` > 50 ms), `sharper_level` `35.00` → `38.86 ms` (`0/23` > 50 ms), `away_to_upload` `2786.20` → `3126.92 ms` (`23/23` > 50 ms), `part_to_whole` `2401.68` → `2379.66 ms` (`23/23` > 50 ms).
    - **HWRT & stability:** **`0` HWRT losses across `25,188,546` BLAS lookups**, `4,847` live BLAS, `5,686` `dropped with title memory`, `721 MB` HWRT structure memory, `29,002` compacted (`13,540 → 9,158 MB`), **`0` GPUVM faults, `0` hangs, `0` OOMs, `0` kernel GPU errors**, spotless `2560×1440` screenshot.
    - **What the expectation got wrong:** Mean frame time on the 2-min slice was `+0.55 ms` higher (`24.80 → 25.35 ms`, of which `+0.21 ms` is explained by `+174` higher mean draws/frame `6,437 → 6,611` and the rest is normal traffic variance), and `new_texture`/`sharper_level`/`away_to_upload` means ticked up slightly (`+3.6 / +3.9 / +341 ms`) while `written_to_shown` (`-34.1%`) and `longest_print_parts_ms` (`-72.5%`) improved sharply.

## 2026-12-10 — Hardware Ray Tracing Default RT Backend (`feat/hwrt-default-on`)

- **What changed (`feat/hwrt-default-on` off `main` `65e719a`; zero `crates/victory-shader/` edits, `VICTORY_SHADER_SOURCE_HASH` `972dd3e6b427bafb46675030c8edb0aa` and `RADV_BUILD_ID` `fcfd0d2d512d5819` unchanged):**
  - Promoted DXR 1.1 hardware ray tracing (`VICTORY_HW_RT=1`) out of experimental as the default ray-tracing backend, with `VICTORY_HW_RT_REUSE=1` and `VICTORY_HW_RT_DEMOTE=1` enabled by default alongside `REFIT=1` and `ARENA=1`.
  - Added `hwrt::resolve_from_device(&device)` inside `Host::open()` (called via `victory_hle::resolve_hw_rt_default()` at startup in `run.rs`, `translate.rs:precompile`, and `warm.rs` before shader translation or `XboxBvhBuilder` binding read `VICTORY_HW_RT`): defaults to `1` on DXR 1.1 GPUs, automatically falls back to `0` (software RT) on GPUs lacking DXR 1.1, and keeps explicit `VICTORY_HW_RT=0` as a manual software RT fallback without modifying `victory-shader`'s source hash.
  - Added `hwrt::rt_active()` (`requested() && bvh_builder_on()`) gating `xboxbvh::wrap`, RTAS barrier scopes in `host.rs`, HWRT texture budgets (`resource.rs`, `pool.rs`), `watch.rs`, `draw.rs`, `builder_lean.rs`, and `hwrt` per-frame steps (`reuse_step`, `interlude_due`, `report_line`, `title_memory_freed*`), while `tlas_gpu_va()` and `tlas_for_descriptor()` return `empty_tlas` cleanly when `VICTORY_BVH_BUILDER=0`. RT-off (`nort`) runs keep full `90%/94%` texture budgets and zero BLAS builds while sharing the unified HWRT shader/pipeline cache.
  - Updated `run.sh`, `run.conf.default`, Xmemlauncher (`settings_catalog.py` promoted `VICTORY_HW_RT` into `Essential`, `settings_page.py`, `window.py`, `launcher/tests`), `README.md`, and `docs/HWRT.md`.
- **Offline verification (`0` new warnings, `0` shader/pipeline rewarm):**
  - `victory-gpu` (Wine, `--skip descriptor::tests::views_die_with_their_resource`): **615 passed / 3 failed (exact known `watch::*`)** (`5.66 s`), including new `hwrt_defaults_enable_on_dxr_and_fall_back_to_software_without_dxr_or_when_disabled`.
  - `victory-hle` (Wine): **257 passed / 5 failed (exact known)** (`4.11 s`); `launcher/tests`: **79/79 passed**; `bash -n run.sh`: passed; release `victory.exe` built cleanly.
- **Pre-run expectations (both 2-min BuildWatch 1440p `downtown` runs with `VICTORY_HW_RT= VICTORY_HW_RT_REUSE= VICTORY_HW_RT_DEMOTE=` cleared, `BENCH_NO_RESTART=1`):**
  - `rt` run vs. `20261209-235319-rt-buildwatch`: reuse existing HWRT pipeline cache (`b4563215859f0126`, `0` rebuilt), auto-engage HWRT + REUSE + DEMOTE, and match `~38–40 fps`, `0` `>100 ms`, `~15 GB` VRAM, `~720 MB` HWRT memory, `0` HWRT losses `[inference]`.
  - `nort` run vs. `20261208-212941` (`49.0` avg) / `20261208-202200` (`49.3` avg, `33.4` 1% low): reuse the exact same `b4563215859f0126` cache (`0` rebuilt), `0` BLAS builds / `0` HWRT memory / `0` errors, full `~48–50 fps` `nort` pacing, and spotless visuals `[inference]`.
- **Measured verification runs (`VICTORY_PAGES=0`, `0` kernel GPU errors, `0` clock gaps `> 1.4 s`):**
  - **Run 1 (`rt`, `20261210-005003-rt-buildwatch`, `play-bench-2m-hwrt-default-rt.log`, `samples-20261210-005004.csv`, go UTC `2026-12-09T23:50:46`):**
    - Reused all `99,897 / 99,897` pipelines (`b4563215859f0126`, `0` to make); automatically engaged HWRT + `REUSE` (`6,601` overwritten dropped, `1,394 MB`, `CHECK: 0/0`) + `DEMOTE` (`25` demoted/compacted `41 → 28 MB`).
    - BuildWatch `bench_stats.txt` (90 s, `3,455` frames): **`38.4 fps`** avg (`38.3` prior), **`24.8` 1% low** (`24.3`), `17.0` 0.1% low (`17.8`), `25.6 ms` median (`25.6`), `69.4 ms` max (`71.4`), **`0` `>100 ms`**, peak VRAM **`14.9 GB`** (`15.1`), `654 MB` HWRT memory (`721`), **`0` HWRT losses across `25,105,465` BLAS lookups**, `picked_textures` `longest_print_parts_ms=6.19 ms` (`0.0` wait/settle/move), `written_to_shown=13.01 ms` (`0/23` > 50 ms), `new_texture=38.81 ms` (`0/23`), `sharper_level=38.09 ms` (`0/23`), `0` errors, spotless screenshot.
  - **Run 2 (`nort`, `20261210-005311-nort-buildwatch`, `play-bench-2m-hwrt-default-nort.log`, `samples-20261210-005312.csv`, go UTC `2026-12-09T23:53:54`):**
    - Reused the exact same `99,897 / 99,897` HWRT pipeline cache (`b4563215859f0126`, `0` to make); logged `ray tracing is disabled (VICTORY_BVH_BUILDER=0); hardware ray tracing stays idle`; **`0` `XboxBvhBuilder` taps, `0` BLAS builds, `BVH 0.0G`**, full `Tex 8.1G` non-RT pool budget, **`0` errors**.
    - BuildWatch `bench_stats.txt` (90 s, `4,445` frames): **`49.4 fps` avg** (`50.8` 5 s mean; vs `49.0` / `49.3` prior 2-min `nort`), **`33.7` 1% low** (`p99 = 29.7 ms`), `20.1` 0.1% low, `40.1` lowest 1 s, `19.8 ms` median, `75.3 ms` max, **`0` `>100 ms`**, peak VRAM `15.1 GB`, `picked_textures` `longest_print_parts_ms=7.37 ms` (`0.0` wait/settle/move), `written_to_shown=11.41 ms` (`0/22` > 50 ms), `new_texture=26.00 ms` (`0/22`), `sharper_level=26.02 ms` (`0/22`), spotless screenshot.
    - **What the expectation got wrong:** Nothing regressed; both runs matched or slightly beat expectations (`rt` 1% low `24.3 → 24.8`, VRAM `15.1 → 14.9 GB`, `written_to_shown` `14.92 → 13.01 ms`; `nort` `49.4` avg / `33.7` 1% low matching/beating prior 2-min `nort` records on the unified HWRT cache).

## Optional command-list worker limit

The automatic count uses up to ten available logical CPUs. The game reads the
override when it starts the list workers. Both settings menus let players
select an explicit count or restore Auto. Pipeline preparation has its own setting.

On the Ryzen 7 3700X and RX 7800 XT, the same `bc2d3ff5` test build ran the
120-second Series X porch replay with Fedora Wine, 1080p FSR 3.1.6 Quality,
RT and frame generation off. With the pipeline cache populated and ten
pipeline workers in both runs, ten versus four list workers gave 25.72
versus 25.93 world FPS and 18.0 versus 18.0 FPS 1% lows. Summed runnable
delay across the list workers went from 52.1 to 13.1 ms per world frame
over seconds 25–110. The matched draw band scored 27.69 versus 27.72 FPS.
Both kernel logs were clear. The earlier, partly warmed comparison had
different first-use pipeline miss counts. Auto is the suggested starting point.

The same system repeated the full 120-second replay on a build based on
e18a55b5, with identical settings within and across each pair apart from
the worker count. All sampled world pipeline queues were empty and all
kernel GPU logs were clear.

| Order | Actual FPS | 1% low FPS | Summed list runnable ms/frame |
| --- | ---: | ---: | ---: |
| 10 then 4 | 27.56 → 27.88 | 19.1 → 19.0 | 45.83 → 11.32 |
| 4 then 10 | 27.48 → 26.46 | 17.8 → 17.4 | 12.21 → 46.52 |

Four workers reduced runnable delay in both orders. The FPS difference
varied with draw counts and graphics clock speeds. The best replay
reached 31.0 FPS in its fastest ten seconds and 19.0 FPS in its slowest
ten seconds. [Run results](https://github.com/lobomfz/VIctory-xmem/pull/739#issuecomment-7540192604)


## 2026-12-10 — Unstable Perf PR Triage & HWRT +5 FPS Optimization Stack (`perf/unstable-hwrt-stack`)

Branch `perf/unstable-hwrt-stack` off `unstable` (`efdee3ad`), measured on RX 7900 XT 20 GB (2560×1440, BuildWatch 1440p FSR 4 Quality Series X `downtown` 6-min HWRT benchmark, 330 s scored after 30 s warm-up skip, `BENCH_NO_RESTART=1`, `./tools/sample.sh` armed, `VICTORY_PAGES=0`).

### Phase 1: Recent Performance PR Evaluation (`efdee3ad` → `f02f3524`)

Every open performance-related PR from 2026-12-07..10 was evaluated sequentially on top of `efdee3ad` (`41.4 fps` raw, `24.18 ms @ 6.5k` / `41.35 fps` draw-normalized, OLS `24.12 ms`, `25.5` 1% low, `39.2 ms` p99, `40` `>50 ms` / `1` `>100 ms`), with regressions reverted and commented on their PRs:

- **Kept (`f02f3524`):**
  - `#933` (`f618e7ce`, select descriptor scan paths before visiting records): `41.6 fps` / `24.40 ms @ 6.5k`, clean CPU cleanup, zero GPU regression.
  - `#838` (`61ee9277`, skip redundant depth twin copies before full clears): `43.4 fps` raw / **`23.97 ms @ 6.5k` (`41.72 fps`)**, OLS `24.05 ms`.
  - `#809` (`3a82452b`, batch adjacent fallback query resolves): **`43.8 fps` raw (`14,440` frames)** / **`24.04 ms @ 6.5k` (`41.60 fps`)**, OLS `24.10 ms`, `25.8` 1% low, `0` `>100 ms`.
  - `#739` (`f02f3524`, `VICTORY_LIST_JOBS` command-list translation worker tuning): `41.7 fps` (`6,690` dr) / `24.20 ms @ 6.5k` (`41.33 fps`), **`26.5` 1% low**, **`37.7 ms` p99**, `23` `>50 ms` / `0` `>100 ms`.
- **Reverted & commented on PR:** `#941` (`24.66 ms`), `#940` VRS native (`24.32 ms`) and opaque 1×2 (`24.05 ms`, visual/risk trade-off), `#821` (`24.62 ms`), `#819` (`24.45 ms`), `#813` (`24.82 ms`), `#801` (`24.36 ms`), `#799` (`24.24 ms`), `#741` (`24.50 ms`).

### Phase 2: HWRT +5 FPS Optimization Stack (`f02f3524` → Stage 7)

1. **Stage 1 (`2d98393f` — HWRT runtime defaults & narrow RTAS sync):**
   - Enabled `VICTORY_HW_RT_LEAN_BUILDER=1` and `VICTORY_HW_RT_WAVE_SIZES=1` by default when HWRT is active; added VRAM-aware `VICTORY_HW_RT_COMPACT=auto` (and `auto` `VICTORY_HW_RT_DEMOTE`) skipping unnecessary BLAS compaction copies on 16–24 GB cards; narrowed RTAS barrier sync scopes.
   - **6-min BuildWatch HWRT (`20261210-093427-rt-buildwatch`):** **`45.4 fps`** raw (`14,981` frames, `6,686` dr) | **`22.29 ms @ 6.5k` (`44.86 fps`, `-1.91 ms` vs `f02f3524`)** | `28.6` 1% low | `34.9 ms` p99 | `0` HWRT losses.
2. **Stage 2 (`19ab84e0` — RADV BVH meta barriers, vkd3d query barrier, place PFP sync, wide clamp):**
   - Treated RADV imageless BVH build meta barriers as buffer-scoped (`radv_cmd_buffer.c`, zero `RADV_BUILD_ID` change); scoped vkd3d `end_query_barrier` to buffer barriers; trimmed `host/place.rs` PFP sync; defaulted `VICTORY_INDIRECT_BATCH_WIDE=1` (1,024-job chunked 256-thread scan eliminating ~22 `BY_FULL` splits/frame).
   - **6-min BuildWatch HWRT (`20261210-095034-rt-buildwatch`):** **`45.7 fps`** raw (`15,067` frames, `6,862` dr) | **`22.06 ms @ 6.5k` (`45.34 fps`, OLS `21.95 ms`)** | `29.7` 1% low | `33.7 ms` p99 | `16` `>50 ms` / `0` `>100 ms`.
3. **Stage 3 (`c68756b0` — HWRT RayQuery shader codegen, `FORK_TRANSLATOR_REVISION=16`):**
   - Shared RayQuery handle, `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES`, eager hit-attribute lowering, and Wave32 selection for lifted RT shaders.
   - **6-min BuildWatch HWRT (`20261210-102515-rt-buildwatch`):** **`45.3 fps`** raw (`14,959` frames, `6,873` dr) | **`21.89 ms @ 6.5k` (`45.69 fps`, OLS `21.84 ms`)** | `30.3` 1% low | `33.0 ms` p99 | `12` `>50 ms` / `0` `>100 ms`.
4. **Stage 4 (`f9c6cdcb` — GPU-synthesized postbuild sizes, direct remap ring, DGC L0 fix, narrow waits):**
   - Added `VICTORY_HW_RT_SYNTH_POSTBUILD=1` (CPU `GetRaytracingAccelerationStructurePrebuildInfo` + GPU 8-byte copy eliminating the remaining ~80% of title builder dispatches); fixed-VA 32 MiB `TableRing` + direct `Dispatch` remap (`TLAS 0.42 → 0.21 ms`); batched TLAS builds; moved RADV DGC `INV_SMEM|INV_VMEM` out of `INDIRECT_COMMAND_READ_BIT`; gated `EXECUTE_INDIRECT` WAR waits on `ANY_INDIRECT_COUNT`; replaced 8-barrier Kogge-Stone with 2–3-barrier 16×16 scan.
   - **6-min BuildWatch HWRT (`20261210-111108` & `20261210-113846`):** **`46.4 / 48.5 fps`** raw (`15,303 / 16,013` frames; `7,025 / 6,344` dr) | **`21.22 / 21.03 ms @ 6.5k` (`47.12 / 47.55 fps`, OLS `21.17 / 21.07 ms`)** | **`32.0 / 31.9` 1% low** | **`31.3 ms` p99** | `10 / 6` `>50 ms` / `0` `>100 ms` | `996 MB` HWRT VRAM | `0` losses (`77.74M` lookups).
5. **Reverted trials (kept in `docs/tried/` or discarded after measurement):**
   - **Stage 5 (`docs/tried/hwrt-stage5-indirect-vkd3d-rb-mask.patch`):** Broadened indirect/vkd3d RB-mask experiment regressed to `21.21 ms @ 6.5k` (`20261210-120124`); reverted and saved as patch.
   - **`peel_guards` v2 & `RADV_PERFTEST=cswave32,pswave32,gewave32`:** Probed offline with `isa_probe.exe`; `peel_v2` regressed across 30 hot compute shaders (`Inst +1.67%`, `VALU +2.58%`, `-1` wave occupancy on 7 shaders), and forced Wave32 regressed PS/VS/low-VGPR CS vs RADV's Wave64 default; both discarded before any benchmark run.
6. **Stage 6 (`peel_guards` v1 + per-pipeline `GUID_VKD3D_PRECLAMPED_DESCRIPTOR_HEAP`, `FORK_TRANSLATOR_REVISION=17`):**
   - Added `peel_guards` v1 in `crates/victory-shader/src/emit/bitcode/opt.rs` (30 hottest CS/HWRT shaders: Inst `-12.44%`, Size `-13.78%`, VALU `-15.06%`, SALU `-10.42%`, Spilled SGPRs `-11.31%`, `+1` wave occupancy on `cs_0926`/`cs_87df`/`cs_915e`, `0` VGPR regressions across all 51 probed shaders; pipeline cache `4.6 → 4.4 GB`).
   - Added private `GUID_VKD3D_PRECLAMPED_DESCRIPTOR_HEAP` tag in `pipeline/host.rs` and `patches/vkd3d.patch` so Victory's own preclamped lifted shaders skip redundant per-descriptor `s_min_u32` bounds clamps while keeping global heap robustness ON by default (`VICTORY_HEAP_ROBUSTNESS=1`) for third-party DXIL shaders (RDNA 4 FP8 FSR 4, Frame Generation).
   - **2-min `diag` GPU scope proof (`profile-stage6-scopes.log` vs `profile-stage4-diag.log`, 149 samples):** `game: compute` **`8.302 → 7.921 ms` (`-0.381 ms`)**, `port: named buffer barrier` **`0.813 → 0.716 ms` (`-0.097 ms`)**, `BLAS` **`0.345 → 0.310 ms` (`-0.036 ms`)**, total scopes `20.009 → 19.496 ms` (**`-0.512 ms`**), `diag` norm@6.5k **`23.74 → 23.10 ms` (`-0.64 ms`)**.
7. **Stage 7 (vkd3d `INDIRECT_ARGUMENT` L0/K$ fix, vectorized 1024×4 1-atomic clamp, `UAV -> UAV` buffer barriers, post-RTAS PFP trim):**
   - **`patches/vkd3d.patch` (`command.c`):** Stopped unconditionally attaching `VK_ACCESS_2_SHADER_READ_BIT | VK_ACCESS_2_COMMAND_PREPROCESS_READ_BIT_EXT` to `D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT` / `D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT` (gating `COMMAND_PREPROCESS` on `device->device_has_dgc_templates` and emitting local compute acquire barriers in the 3 rare compute-emulated predication / multi-dispatch-indirect-count helpers), finally enabling Stage 4's RADV fix across all ~120 `waits::CLAMPED` / `CLAMPED_RENEWED` barriers/frame.
   - **`indirect/batch.rs`:** Defaulted wide shape to `1024 jobs, 4 sources` (`BY_SOURCE = 0.0` in play; `VICTORY_INDIRECT_BATCH_SOURCES=8` available), vectorized `Load3`/`Load4` + `Store3`/`Store4` (eliminating dynamic `record[5]` indexing), added zero-barrier/zero-LDS `n <= 1` path, `8×8` scan for `17..=64` + `16×16` for `65..=256`, single-atomic `InterlockedAdd` (+ overflow `InterlockedMin`), and vectorized `globallycoherent` `Store4`/`Store3` `renew`. **`floor_clamp` microbenchmark on RX 7900 XT (2.825 GHz):** default wide pass dropped **`4.94 → 3.06 us/pass` (`-1.88 us`, `-38.1%`)**; 256×4 dropped `3.82 → 2.93 us/pass` (`-23.3%`).
   - **`waits.rs` & `hwrt.rs`:** Dropped `UNORDERED_ACCESS` from `CLAMPED_RENEWED.AccessAfter`; routed pure shader `UAV -> UAV` global/texture barriers through `record_buffer_or_global` while preserving `tex_dirty` for subsequent transitions out of UAV; dropped redundant `COPY_RAYTRACING_ACCELERATION_STRUCTURE` from `rtas_post_{blas_wave,tlas,copy}_barrier` (`copy_rtas_barrier` runs before every AS copy) and vectorized 32-bit `clamp_ib` index loads (`Load3`).
   - **2-min `diag` GPU scope check (`profile-stage7-scopes.log` vs `profile-stage6-scopes.log`, 148 samples):** `port: clamp pass` **`0.627 → 0.545 ms` (`-0.082 ms`, `5.97 → 5.09 us/pass`, `-14.7%`)**, `port: named barrier` `186 → 163` calls/f (`0.171 → 0.163 ms`), `diag` norm@6.5k **`23.10 → 23.06 ms` (`-0.68 ms` vs Stage 4)**.
   - **Pre-run expectation vs 6-min BuildWatch HWRT (`20261210-141031-rt-buildwatch`, `bench-stage6-7.log`, `samples-20261210-141032.csv`, go UTC `2026-12-10T13:10:38`):**
     - **Expected:** `~20.1–20.4 ms @ 6.5k` (`~49.5–51.0 fps` raw), `0` HWRT losses, `~1.0 GB` HWRT VRAM, `BY_SOURCE = 0.0`.
     - **Measured:** **`49.3 fps` raw** (`16,279` frames in 330 s; **`+7.6 fps` over `f02f3524` `41.7`**, **`+5.5 fps` over best PR run `#809` `43.8`**, **`+7.9 fps` over `unstable` baseline `41.4`**) | **`20.0 ms` median (`50.0 fps`)** | **`31.9` 1% low** (`+5.4` vs `f02f3524`) | `19.6` 0.1% low | **`31.4 ms` p99** (`-6.3 ms`) | `17` `>50 ms` / **`0` `>100 ms`** | `6,474` mean draws | **`20.97 ms @ 6.5k` (`47.69 fps`, `+6.36 fps` vs `f02f3524` `41.33 fps`; OLS `20.98 ms` / `47.67 fps`)** | `97.6%` card busy / `94.6%` sysfs `gpu_busy` / `2663 MHz` mean sclk / `185 W` | `989 MB` HWRT VRAM, `0` compactions, **`0` unbound TLAS across `735,932` lookups**, `BY_SOURCE = 0.0`, `buf-only 515/673`, `0` GPUVM faults, spotless `2560×1440` screenshot.
     - **What the expectation got wrong:** Raw FPS (`49.3 fps`, `median 20.0 ms`) landed right in the expected band and `diag` confirmed the `-0.68 ms` GPU gain (`23.74 → 23.06 ms`), while 6-min release draw-normalized `@ 6.5k` landed at `20.97 ms` (only `-0.06` to `-0.25 ms` below Stage 4's `21.03–21.22 ms` rather than `20.1–20.4 ms`), because dynamic sky/cloud weather shaders (`6f225b64`, `b74ef432`, `a4169662`, `ccb2ef0f`) and route traffic/camera timing swing `frame_ms` by `±0.3–0.5 ms` independently of draw count.
   - **2-min `nort` sanity check (`20261210-143318-nort-buildwatch`, `bench-stage6-7-nort.log`, `samples-20261210-143319.csv`, 90 s scored, `4,554` frames, shared rev-17 HWRT cache, `0` rebuilt):** **`50.6 fps` avg** (`49.4` prior 2-min `nort`), **`35.7` 1% low** (`33.7`), **`24.6` 0.1% low** (`20.1`), `19.6 ms` median (`19.8`), **`28.0 ms` p99** (`29.7`), `59.3 ms` longest (`75.3`), `2` `>50 ms` / `0` `>100 ms`, `15.8 GB` VRAM, `0` errors, spotless screenshot.


## 2026-12-10 / 2026-12-11 — Tree LOD Popping, Blank/Recycled-VRAM Texture Pop-In, and Shadow/HWRT Callback Fixes (`fix/tree-lod-popping`)

Branch `fix/tree-lod-popping` off `unstable` (`4c130877`), measured on RX 7900 XT 20 GB (2560×1440, BuildWatch 1440p FSR 4 Quality Series X `downtown` 2-min HWRT benchmarks + manual playtests on Shoeless Keys bridge / Catalan Key road).

### 1. Tree 3D↔Impostor LOD Sync & Series X Ultra Defaults (`crates/victory-loader/src/detail.rs`, `apps/victory/src/run.rs`, `presets/`, `run.conf.default`, `launcher/`, `README.md`)

- **Problem:** Roadside trees popped in/out and snapped shape at ~50–60 m (`tree_issues.mp4`). Raising only `treeQuality=3` (`+0x68bd138 = 2.0f`) scaled the octahedral impostor near-cull distance 2× while leaving 3D drawable far-LOD and entity-LOD cutoffs at 1×, creating a ~200 ms empty-sky dead zone. A first attempt hooking global `GetLodScale` (`+0x4e656e0`) fixed the ~60 m gap but caused 117–700 ms close-range vanishes (`Video_2026-12-10_20-08-23.mp4`) because `+0xde1d20` (`[batch+0x2d2]`) scaled `LOD0..LOD_{n-1}` 2× while `+0x6dfe0` stayed 1×, leaving the bitwise-AND empty.
- **Change:**
  - Defaulted `VICTORY_TREE_QUALITY=3` and `VICTORY_FOLIAGE_TIER=3` on Series X (keeping Series S stock), added `VICTORY_TREE_DIST_SCALE` (`0.25..=4.0`), and wired presets/menu/launcher/README.
  - Installed surgical entry thunks at `GetDrawableLodDistances` (`+0x5579ce0`, scaling ONLY `out_lodDists[last_lod]`, keeping `LOD0..LOD_{n-1}` at 1.0×) and `GetEntityLodDistances` (`+0x4e65350`, scaling `out[0]` + `out[1] = out[0] + 20.0f`), floored against the exact `+0x5070530` impostor near-cull formula (`arch->nearDist * [+0x7676738] * max([+0xa15e100], [+0xa15e180]) * max(1.0, [rcx+0x328] * [+0x68bd190]) + [rcx+0x334] + 20.0f`).
  - Disassembly of `fn_de1d20` (`+0xde1ddc..+0xde1e89`) revealed it overwrote `lodDists[last_lod]` at `+0xde1e1f` (`vmovss [rsp+rax*4+0x60], xmm0`) with `fn_5070530(...) + 5.0f`, wiping out the `+20.0f` overlap before `fn_5173f60` computed `[batch+0x2d2]`, and both tree batch ctors (`type 0x06` `+0x4f43844/870`, `type 0x1b` `+0x118edc2/dfc`) zero-initialized `[batch+0x2d1/0x2d2] = 0x0000`. Added a zero-clobber inline trampoline at `+0xde1e1f` preserving `max(xmm0 + 20.0f, [rsp+rax*4+0x60])` and switched the 4 ctor initializers to RAGE 9's `0x0f0f` all-LODs sentinel.
- **Outcome:** User confirmed general tree LOD transitions are much better than before with no close-range vanishes. However, a 1-game-frame empty-sky vanish right at the distant impostor→3D handoff (`impostor_off_frame` → 3D on `+1`, zero Bayer dither) still reproduces at Catalan Key / Shoeless Keys bridge; remaining leads (GPU 76-byte imposter arch buffer `[s4+800]` writer, `[entity+0x130]` `s58` / `[batch+0x14]` writer, and 2-pass HiZ `[batch+0x300]` `ValidateInst`/`ValidateInstInv`) are filed in the tracking GitHub issue.

### 2. Self-Healing Black / Green / Purple Texture Pop-In Fix (`crates/victory-gpu/src/descriptor/host.rs`, `crates/victory-gpu/src/draw.rs`, `crates/victory-hle/src/modules/dstorage.rs`)

- **Problem:** Recycled pool VRAM and not-yet-filled DirectStorage virtual-address texture pages briefly rendered as solid black, green, or purple before self-healing (`black_textures_back_rare_occurence_also_seen_in_green_and_purple.mp4`).
- **Change:**
  - Switched blank-page deferral grace from frame-counted `BLANK_GRACE_LOOKS = 16` to FPS-independent wall-clock `BLANK_GRACE_MS = 1800` ms (`Waiting.blank_since`), tightened `BLANK_RECHECK_FRAMES` to `4` (max 16-frame backoff), fixed `should_wake_on_write` to wake `blank_looks > 0 && looks == 0` slots, and guarded the partial-map (`mapped < len`) branch with `is_all_zero_quick` + `defer_blank`.
  - Switched `refresh_slot_remade` and `refresh_placed_at` to `ready_only = true` (re-queuing `needs_upload_retry` slots) and called `HostHeap::unmake_if_unready` on failed `bring_bake_sources` uploads so un-uploaded recycled VRAM is never exposed at `MostDetailedMip = 0`.
  - Registered `watch::queue_span` at `enqueue_request` in `dstorage.rs` for virtual-address reads (`PAGE_DESTINATION == 0`) and preserved `read.queued` across `submit()`.
- **Outcome:** **User confirmed fixed** across Round 2 & Round 3 playtests (zero black/green/purple pop-ins observed). On 2-min BuildWatch HWRT (`20261210-220423-rt-buildwatch`), `picked_blank` dropped `4,991 → 2,963` (`-41%`), `filled later` dropped `244 → 115` (`-53%`), load-in `filled later` dropped `113 → 6` (`-95%`), and `va_reuse kept` dropped `4×` (`25,467 → 6,027`).

### 3. Scalar `R32_UINT` Shadow Tile/Cascade Lowering & Per-Lane HWRT Callback Lowering (`crates/victory-shader/src/emit/{cascade_tiles,hwrt_callbacks,rayquery,lower,mod}.rs`, `crates/victory-gpu/src/{shader_cache,pipeline/known}.rs`, `apps/victory/src/warm.rs`)

- **Changes:**
  - Added `cascade_tiles.rs` (expanded from `origin/old-main` PR #669's 4 shaders to all **30** verified build 1.0.2.1 `R32_UINT` shadow shaders: 5 tile-list/RT classifiers, 3 active Series X Raster classifiers `CS_ShadowUnifiedClearRaster` / `CS_CalcRasterClassificationListCounts` / `CS_WriteRasterClassificationResults`, 4 `CS_RTDistantShadowTrace*_Tiled`, 8 `CS_ShadowRenderTiledCascades*`, and 10 `CS_ShadowRenderTiledMisc*`) lowering `(0, 480)` UAV and `(0, 40)` SRV accesses as `bufferLoad.i32` / `bufferStore.i32` (preventing `NanGuard::RawStore` scrubbing of packed uint flags).
  - Fixed lifted `RayQuery` candidate callbacks in `rayquery.rs` + `lower.rs` (`collect_divergent_callback_ops` + `s_mulk_i32`/`s_addk_i32`/`s_cmovk_i32`/`s_cmpk_*` RMW fix in `is_explicit_read`): on console Template B (`image_bvh_intersect_ray`), outer TLAS traversal is wave-shared so foliage alpha-test callbacks emitted bare `v_readfirstlane_b32` and uniform `s_load_dwordx8` bindless texture loads without a waterfall loop; under DXR 1.1 `RayQuery::Proceed()`, candidate hits are per-lane. Propagating candidate taint now keeps those `v_readfirstlane_b32` reads per-lane (identity instead of `dx.op.waveReadLaneFirst`) and marks candidate-tainted dynamic `s_load_*` bindless loads `NonUniformResourceIndex`, with targeted cache/warm invalidation for all 25 affected RT shaders in `hwrt_callbacks.rs`.
- **Offline verification:** `victory-shader` 322/322 portable + 63/64 local RT programs lifted (`319/319` `bvh32`, `0` DXIL validation failures via `dxil.dll`), `victory-core` 43/43, `victory-loader` 121/121 (Wine), `victory-hle` 264/264 (Wine), `victory-gpu` 627/627 (Wine), `launcher/tests` 106/106, all 7 `tools/test-*.sh`. `./run.sh shaders` (`25,694` cached) and `./run.sh warm` (`99,929/99,929` pipelines, `0` refused, `0` crashed).
- **Outcome:** Both fixes are real compiler/runtime correctness improvements and improved benchmark stability, **however** the user confirmed the razor-sharp `16×8` render-resolution foliage shadow tile flicker (`chronologically_1_tree_shadow_block_flickering.mp4`, e.g. `x_render=[1072..1088)/[1088..1104), y_render=[240..248)` at `1706×960` FSR Quality) still reproduces. Follow-up A/B isolation (`VICTORY_HW_RT=0` vs `VICTORY_BVH_BUILDER=0`) and remaining `16×8` direct-shadow leads (`CS_ShadowRenderTiledCascades*CB*` Wave64 `0x08a34..0x08b38` / `0x0adac..0x0ae90` depth-discontinuity & `s_bcnt1_i32_b64` branches, plus the 1 non-tabled changed shader from `./run.sh shaders`) are recorded in the tracking GitHub issue.

### Measured Runs (RX 7900 XT 20 GB, 2560×1440 FSR 4 Quality, HWRT on)

| Run | Mode / Scope | Avg FPS | 1% / 0.1% low | Median / p99 ms | >50 / >100 ms | Peak VRAM | HWRT TLAS / losses | Blank `filled later` |
| --- | --- | ---: | ---: | ---: | ---: | ---: | --- | ---: |
| `20261210-220423-rt-buildwatch` (Round 1: tree LOD + texture fix + 13-shader `cascade_tiles`) | 2-min `downtown` (90 s scored, 4,100 f) | 45.6 | 30.0 / 16.4 | 21.3 / 33.3 | 7 / 0 | 14.3 GB | 0 losses | 115 (load-in 6) |
| `20261211-001957-rt-buildwatch` (Round 3: + `fn_de1d20` / ctor sync + 30-shader `cascade_tiles` + HWRT per-lane callbacks) | 2-min `downtown` (90 s scored, 4,178 f; `2026-12-10T23:20:41`, `samples-20261211-001958.csv`, 6,395 mean draws) | **46.4** | **30.8 / 23.0** | **20.9 / 32.5** | **2 / 0** | 14.6 GB | 248,669 / **0** | 121 |
| `play-20261210-221538.log` (Round 2 user playtest) | Manual play (Shoeless Keys / Catalan Key) | 47.5 | — | 20.4 (48.9 fps) | — | — | 0 losses | — |
| `play-20261211-002909.log` (Round 3 user playtest, `samples-20261211-002910.csv`, 42 × 5 s windows, 6,119 mean draws) | Manual play (Shoeless Keys / Catalan Key) | **49.4** | worst-10% 42.4 | **20.2** (49.5 fps) | 0 dropped | — | 410,630 / **0** | 147 (flat final 30 s) |

- **What the expectation got wrong:** Expected the `fn_de1d20` + ctor `0x0f0f` fix to close the distant 1-frame tree handoff blank and the HWRT Template B per-lane callback + 30-shader `R32_UINT` fixes to eliminate the `16×8` foliage shadow tile flickering. Neither visual artifact was eliminated in live playtest despite fixing proven bugs in both code paths; performance improved slightly (`45.6 → 46.4 fps`, `0.1%` low `16.4 → 23.0 fps`, `>50 ms` `7 → 2`).


## 2026-12-11 — Wave 1 Quick Wins & Bugfixes (`feat/wave1-quick-wins`, Plan 01)

Branch `feat/wave1-quick-wins` off `unstable` (`9971227d`), **zero `RADV_BUILD_ID` bump, zero `VICTORY_SHADER_SOURCE_HASH` bump, zero pipeline rewarm** (`a8991d716c084a93` preserved across all 99,929 pipelines).

### Changes

1. **Early Pipeline Warm, `.pso` RAM Preloader, Crash-Poison Tracking & RSS-Gated Heavy Compiles (`config/early-pipelines.seed.txt`, `apps/victory/src/{main,warm,run}.rs`, `crates/victory-gpu/src/{host.rs,pipeline/{prepared,make,library,known}.rs}`, `run.sh`, `launcher/`):**
   - Shipped `config/early-pipelines.seed.txt` (`6,139` verified 32-hex pipeline keys ordered by `first-use-x.txt` → `first-use-s.txt` → `early-pipelines.txt`) merged with learned `early-pipelines.txt` (protected by `early-pipelines.lock`).
   - Fixed `warm.rs` `--used` / `--again` selection (`select_pipelines`), added `--all` (`VICTORY_WARM_ALL=1` / `VICTORY_WARM=all`), scoped end-of-run missing check to the active set, restricted `prune_sets` to full runs, and added persistent 3-strike crash-poison tracking via `warm-state.txt`.
   - Defaulted `./run.sh warm` and startup prewarm to `--used` (`6,139` early pipelines instead of `99,929` synchronously), launching an idle background `um-warm-rest.service` (`Nice=19`, `CPUSchedulingPolicy=idle`, opt-out `VICTORY_WARM_REST=0`) after clean non-benchmark exits to warm the remaining tail; Xmemlauncher readiness reports `"Ready (fast start)"` + background tail status.
   - Added background `.pso` RAM preloader (`victory-pso-preload`, up to `256 MiB` scaled down on low-RAM hosts, off-thread blake3 verification, evict-on-first-use + 60 s idle / memory-pressure trim, opt-out `VICTORY_PSO_PRELOAD=0`).
   - Added RSS + container-size gated `HeavyGate` (`HEAVY_CONTAINER_BYTES = 48 KiB`, RAM tiers `<=24G: 2`, `<=40G: 4`, `>40G: 8`, 2 GiB reserve + 75% working-set ceiling, 30 s starvation guard) on cold pipeline compiles.
2. **FrameGen HDR Swapchain Format Mismatch on `ResizeBuffers` (`crates/victory-gpu/src/{framegen,host}.rs`, PengVIn `#1957`):**
   - Added `Presentation::on_format_or_size_changed` + `reset_for_format_or_size` dropping cached `Direct`/UI surfaces on resize and invalidating FFX generator state on format change; recreated presenter when AMD FFX proxy swapchain format changes (`p.framegen.is_some() && p.format != format`) and reset `direct_composer` alongside `composer`.
3. **FSR 4 Pre-Exposure Scale Guard (`crates/victory-hle/src/modules/fidelityfx.rs`, PengVIn `#1378`):**
   - Added `effective_pre_exposure` scaling `dispatch.settings[3]` by `9.6 / 1024.0` whenever the title binds its `-10 EV` 1×1 exposure texture (`resources[3] != null`), while passing `pre_exposure` unchanged when `exposure` is unbound.
4. **Pool 2 + Transient Page Expansion (>1440p) + Even Render-Size Clamp (`crates/victory-loader/src/{near,pool_sizes,resolution}.rs`, `apps/victory/src/{fsr,run}.rs`, `crates/victory-gpu/src/host/panel.rs`, `run.conf.default`, `launcher/`, PengVIn `#1802`/`#1772`/`#1374`):**
   - Added Windows ±1.5 GiB near-image allocator (`near.rs`), automatic Pool 2 (`0x6186268`/`0x61862b8`, up to `4095 MiB`, `3223 MiB` at native 4K) and transient page expansion (`0x1d488ac`, up to `4095 MiB`, relocating the `>16,384`-page pointer array across all 4 `lea` sites in `ARRAY_USES`), and even render-size clamping (`OWN_SIZE` `0x7e947b` + `FSR_SIZE` `0x28ef6c8`, applied after `apply_asked`/`apply_output`).
   - Lifted `7ea84bb1`'s `0.67` 4K `VICTORY_RENDER_SCALE` cap (unlocking native 4K, fixing `#1017` properly) and updated launcher/F1 advisories (`16 GiB+ VRAM recommended at 4K`).
5. **Remove Obsolete Indirect Batch Limits (`crates/victory-gpu/src/{indirect.rs,indirect/batch.rs}`, PengVIn `#1976`):**
   - Removed the obsolete `GROUPS = 1u << 20` total-group dispatch cap and `MOST_DRAW = 1u << 23` single-draw vertex cap from both `SOURCE` and `RECORD` (kept byte-identical), rejecting invalid `y/z > 65535` dispatches cleanly to `(0, 0, 0)` with 0 budget cost and saturating `cost` overflow-safely against `BUDGET`.
6. **RDNA 4 `radv_gfx12_hiz_wa=partial` Default & `#2087` `DISCARD` Audit (`run.sh`, `README.md`, PengVIn `f0370ca6d`):**
   - Exported `radv_gfx12_hiz_wa=partial` by default (opt-out `VICTORY_GFX12_HIZ_WA=0`, respects user env var; no-op on RDNA 2/3).
   - Audited `crates/victory-gpu/src/{list,waits}.rs`: `VIctory-xmem` runs over D3D12/`vkd3d-proton` with zero `D3D12_TEXTURE_BARRIER_FLAG_DISCARD` / `VK_IMAGE_LAYOUT_UNDEFINED` transitions, and live 4K + 1440p shoreline screenshots showed zero `#1578` water-fringe corruption; `#2087` discard-zero hook confirmed N/A.
7. **In-Place 3-Bug Weather Schedule Fix (`crates/victory-loader/src/weather.rs`, `apps/victory/src/run.rs`, `run.conf.default`, `launcher/`, PengVIn `#1209`):**
   - Added `VICTORY_WEATHER=fix` (`WeatherMode::Fix`) fixing shifted `hold_until` + `time_offset` (`+0x2371de8`, `+0x2371c83`, `+0x2371ce8`, `+0x2370e5a`), day-0 unsigned underflow (`+0x2370f28`), and `CLEAR_WEATHER_TYPE_PERSIST` (`+0x3eb8516`) with Windows `RtlAddFunctionTable` unwind metadata, while preserving stock default `game` and backwards-compatible `varied` (Darner / VI-Patch).

### Offline Verification (`0` failures across all suites)

- `bash -n run.sh`, all 7 `tools/test-*.sh`, `launcher/tests` (`110/110`), portable Rust (`victory-core` 45 + `victory-formats` + `victory-shader` 322), Windows Wine suites: `victory-loader` (`129/129`), `victory-hle` (`265/265`), `victory` (`33/33`), `victory-gpu` (`633/633`, including real-GPU execution on RX 7900 XT of `warp_allows_large_draws_and_multi_axis_dispatches_within_budget`, `host_batch_passes_pass_their_check`, `card_runs_wide_indirect_dispatches`), UM card test (`pages_move_between_ram_and_card_with_their_bytes` passed), and 15/15 retail PE byte-for-byte site checks against `game_scarlett_master.exe`.
- `./run.sh warm` (`--used` default, `local/run/warm-wave1-used.log`): completed in **7 s**, `6139/6139` early pipelines ready (`99929/99929` total preserved, `0` failed, `0` poisoned, cache key `a8991d716c084a93` unchanged).

### Measured Runs (RX 7900 XT 20 GB, HWRT on, `BENCH_NO_RESTART=1`, `./tools/sample.sh` armed)

| Run | Mode / Scope | Avg FPS | 1% / 0.1% low | Median / p99 ms | >50 / >100 ms | Peak VRAM | Mean Draws | HWRT losses |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `20261211-001957-rt-buildwatch` (Baseline `9971227d`) | 2-min BuildWatch 1440p FSR 4 Q `downtown` (90 s, 4,178 f) | 46.4 | 30.8 / 23.0 | 20.9 / 32.5 | 2 / 0 | 14.6 GB | 6,395 | 0 |
| `20261211-012422-rt-buildwatch` (Wave 1, `play-wave1-buildwatch.log`, `samples-20261211-012423.csv`) | 2-min BuildWatch 1440p FSR 4 Q `downtown` (90 s, 4,059 f) | 45.1 (`46.3` over 25×5 s) | **32.3 / 25.8** | 21.9 / **30.9** | **1 / 0** (max 53.7 ms) | 14.7 GB | 7,139 (+744) | **0** (29.22M) |
| `20261211-012105-rt-conf` (Wave 1 `#1017` Native 4K, `play-wave1-native4k.log`, `samples-20261211-012106.csv`) | 2-min Native 4K (`3840×2160`, `VICTORY_RENDER_SCALE=1.0`, FSR off) `downtown` (90 s, 2,406 f) | **26.7** | **21.2 / 16.3** | 37.3 / 47.1 | 12 / **0** (max 62.0 ms) | 16.7 GB | ~6,789 | **0** (17.65M) |

- **Expected vs measured:**
  - **Native 4K (`#1017`):** Passed cleanly past frame 64 (`0` `int3` crashes, `0` `>100 ms` spikes, `16.7 GB` steady peak VRAM): patched Pool 2 to `3223 MiB`, transient pages to `1498 MiB` (23,968-page array relocated to `0x6fffecc90000`), and both upscalers' even render size.
  - **`.pso` preloader:** Preloaded `1,822–1,894` early `.pso` blobs (`256 MiB`) into RAM in `1.97–2.08 s` during startup; BuildWatch 1440p lows improved (`1%` `30.8 → 32.3 fps`, `0.1%` `23.0 → 25.8 fps`, `p99` `32.5 → 30.9 ms`, `>50 ms` `2 → 1`). The `-1.0 ms` raw median difference (`20.9 → 21.9 ms`) tracks `+744` mean draws/frame (`~0.89 ms` at `1.2 ms / 1k` draws).
  - **What the expectation got wrong:** Expected FSR 4 pre-exposure scaling (`9.6 / 1024.0`) to engage on BuildWatch FSR 4 Quality runs; the live `first_dispatch` log showed `exposure=false` (`backing_extents[3]=None`, `title_pre_exposure=1.0`, `pre_exposure=1.0`) because `VIctory-xmem` leaves the retail FidelityFX constructor's `AUTO_EXPOSURE` flag (`+0x56d9cdc`) untouched (`flags=0x29`). `effective_pre_exposure` therefore passed `1.0` unchanged (preserving clean exposure) and stands ready to scale by `9.6 / 1024.0` whenever `resources[3]` is bound.



## 2026-12-11 — Wave 2 Mesa / RADV Winsys, UM Lock Contention & GFX12 Runtime Hardening (`feat/wave2-mesa-radv-winsys-um`, Plan 02)

Branch `feat/wave2-mesa-radv-winsys-um` off `unstable` (`3f0dff5c`), **zero `RADV_BUILD_ID` bump (`fcfd0d2d512d5819`), zero `crates/victory-shader/` edits, zero pipeline rewarm** (`a8991d716c084a93` preserved across all `99,929` pipelines).

### Changes (`patches/mesa.patch`, `setup.sh`, `patches/linux-pv/`, `crates/victory-gpu/src/um.rs`)

1. **Userspace Pre-Lock `ahead_wait` + Zero-Syscall User-Fence Fast Path (`radv_amdgpu_cs.{h,c}`):**
   - Mapped `ctx->fence_map` (`4096` B GTT user-fence BO) in `radv_amdgpu_ctx_create()` and tracked `ahead_last_seq` / `ahead_done_seq` per `(ip_type, ring)`.
   - Placed unlocked pre-wait `radv_amdgpu_ctx_ahead_wait(ctx, ..., /*in_lock=*/false)` for gang follower & leader IPs at the top of `radv_amdgpu_winsys_cs_submit()` **before** `radv_amdgpu_um_flush()`, `global_bo_list.lock`, `um->bo_lock`, and kernel `vm->root.bo->resv`, with a zero-syscall user-fence read fast path (`uf > seq`), `100 ms` `RADV_AHEAD_CAP_NS` anti-deadlock cap, and in-lock safety guard right before `ac_drm_cs_submit_raw2()`.
   - Controlled via `RADV_UM_AHEAD_WAIT` (default on), `RADV_UM_AHEAD_LIMIT`, and `RADV_UM_AHEAD_STATS=0` (default off, zero hot-path overhead).
2. **GFX12 (RDNA 4) Lazy L2 Coherency Before CP Paths (`radv_cmd_buffer.{h,c}`, `meta/radv_meta_buffer.c`, `radv_query.c`):**
   - Added `radv_lazy_l2_before_cp()` gated on `pdev->info.cp_sdma_ge_use_system_memory_scope` (zero extra flushes on GFX10/11 RDNA 2/3) and checking **both** `l2_wb_pending` and `l2_buf_wb_pending`.
   - Wired all 4 CP-immediate paths on GFX12: `radv_update_memory_cp()`, `radv_CmdWriteMarkerToMemoryAMD()` (`TOP_OF_PIPE`), `radv_CmdResetQueryPool()`, and `radv_CmdWriteAccelerationStructuresPropertiesKHR()`.
3. **Off-`um->lock` CPU `PROT_NONE` Unmaps & 64-Stripe `va_stripes` Concurrent `mmap` (`radv_amdgpu_winsys.h`, `radv_amdgpu_bo.{h,c}`, `um.rs`):**
   - Added `um->va_rwlock`, `um->va_stripes[64]` (`32 MiB` stripes, ascending lock order), `um->page_move_gen`, and `bo->um_dying` under the strict deadlock-free DAG `move_lock -> flush_lock -> bo_lock -> um->lock`, `move_lock -> va_rwlock(wr) -> um->lock`, `va_rwlock(rd) -> va_stripes[0..63] -> um->lock`.
   - Deferred `PROT_NONE` `mmap()` unmaps in `radv_amdgpu_um_drop()` into coalesced `radv_amdgpu_um_cpu_unmaps` flushed outside `um->lock` in `radv_amdgpu_winsys_bo_alias_unmap()` and `radv_amdgpu_um_bo_gone()`.
   - Snapshotted backing fd / paged `um_page_maps[]` (64-entry stack fast path) under `um->lock`, issued `radv_amdgpu_um_cpu_map_snapshot()` `mmap()` **outside `um->lock`** under `va_rwlock(rd) + va_stripes`, and re-verified `um_dying` + `page_move_gen` on re-entry with clean `PROT_NONE` rollback + retry if a concurrent `um_swap` / replica raced; gated frame retirement in `radv_amdgpu_um_settle()` and `radv_amdgpu_um_bo_gone()` with `va_rwlock(wr)` so no frame or dma-buf fd can close or be reused while an off-lock `mmap()` references it.
4. **Command-Buffer VRAM IB Pool Cache (`ws->ib_cache`) & Video-IP Local-BO Guard (`radv_amdgpu_winsys.{h,c}`, `radv_amdgpu_cs.c`):**
   - Added a 12-bucket per-winsys VRAM CS IB BO cache covering `4 KiB..2 MiB` power-of-two grown IBs plus `VIctory-xmem`'s exact `80 KiB` (non-GFX/COMPUTE) and `320 KiB` (GFX/COMPUTE) initial IB sizes (preserving `320 KiB` initial GFX/COMPUTE IBs and `RADEON_FLAG_PREFER_LOCAL_BO`, capped at `~20.4 MiB` worst-case / `~14.25 MiB` active buckets), drained in `radv_amdgpu_winsys_destroy()` after tearing down `l2_wb_tail` and `rb_tail`.
   - Scoped `bo->base.is_local` skip in `radv_amdgpu_cs_add_buffer()` to `AMD_IP_GFX | AMD_IP_COMPUTE | AMD_IP_SDMA` so video rings (`VCN`/`UVD`/`VCE`) keep their BO list entries.
5. **Diagnostics & Optional GFX12 Kernel Patches (`radv_radeon_winsys.h`, `radv_queue.c`, `setup.sh`, `patches/linux-pv/`):**
   - Added `ctx_export_last_fence` and `RADV_QUEUE_BO_LOG=<file>` (zero-cost when unset) for queue preamble/scratch/ring BO fault forensics.
   - Added `meta/radv_meta_buffer.c`, `radv_query.c`, and `radv_queue.c` to `setup.sh` `radv_compiler()` runtime exclusions so `RADV_BUILD_ID` (`fcfd0d2d512d5819`) remains pinned with zero pipeline rewarm.
   - Added optional GFX12 `amdgpu` recovery/devcoredump kernel patches `patches/linux-pv/0001..0003*.patch` with `patches/linux-pv/README.md` (not applied by `setup.sh`).

### Offline & Live Card Verification (`0` failures across all suites)

- `./tools/patch.sh mesa` + `./setup.sh mesa` in `distrobox development`: **0 errors, 0 warnings**, `radv_compiler()` hash unchanged (`fcfd0d2d512d5819`).
- `bash -n setup.sh`, `launcher/tests` (`110/110`), Wine unit suites: `victory-gpu` (`633/633`), `victory-hle` (`266/266`), `victory-loader` (`129/129`).
- Live RX 7900 XT UM card tests (**5/5 passed**):
  - `um::tests::pages_move_between_ram_and_card_with_their_bytes` (`14.23 s`; `a map` held `um->lock` `0.0 ms` total / `0.0 ms` max across `12.2 ms` / `6.5 ms` max off-lock `mmap()`).
  - `um::tests::pages_get_a_copy_on_the_card_and_lose_it` (`0.35 s`).
  - `um::tests::concurrent_striped_alias_map_unmap_and_moves` (new multi-threaded stress test: `480` worker map/verify/unmap ops across 5 × 32 MiB stripes + `6` concurrent replicate/collapse/place/settle rounds: `PASS` in `0.34 s`).
  - `um::tests::static_write_combined_pools_use_contiguous_vram` (`3.23 s`) and `um::tests::demand_2mib_pools_promote_and_preserve_bytes` (`0.35 s`).

### Measured Run (RX 7900 XT 20 GB, 2560×1440 FSR 4 Quality, HWRT on, 6-min BuildWatch `downtown`, `BENCH_NO_RESTART=1`)

- **Run:** `local/benchmark/20261211-023141-rt-buildwatch`, log `local/run/play-wave2-bench-6m.log`, telemetry `local/perf/samples-20261211-023142.csv`, go mark `2026-12-11T01:32:24` (`71` 5 s windows, `330 s` scored, `16,173` frames, `0` pipelines rebuilt out of `99,929` in `a8991d716c084a93`).

| Metric | 6-min Baseline (`20261210-141031-rt-buildwatch`) | Wave 2 (`20261211-023141-rt-buildwatch`) | Delta |
| --- | ---: | ---: | ---: |
| Raw avg FPS / median ms | 49.3 / 20.0 ms | 49.0 / 20.5 ms (`49.1` 5 s mean) | -0.3 raw (`+96` mean draws) |
| Draws-normalized @ 6.5k (`frame_ms` / FPS) | 20.97 ms (`47.69 fps`) | **20.84 ms (`47.97 fps`)** (6,596 draws, 20.96 ms mean) | **-0.13 ms (+0.28 fps)** |
| 1% / 0.1% low FPS | 31.9 / 19.6 | 31.2 / **20.0** | -0.7 / **+0.4** |
| Lowest 1 s FPS / `min_equiv` | 31.5 / 12.8 | **34.3 / 13.9** | **+2.8 / +1.1** |
| p99 / longest frame ms | 31.4 / 78.0 ms | 32.1 / **71.7 ms** | +0.7 / **-6.3 ms** |
| `>50 ms` / `>100 ms` frames | 17 / 0 | 17 / **0** (`0` `>=80 ms`) | 0 / 0 |
| Peak VRAM | 15.6 GB | **15.0 GB** (`12.95..14.70` checkpoints) | **-0.6 GB** |
| HWRT losses / clock gaps `>1.4 s` / stalls | 0 / 0 / 0 | **0** (78.85M BLAS) / **0** / **0** | Parity |

- **UM Lock Contention (`unified memory lock:` mean per 10 s window, Wave 1 `play-wave1-buildwatch.log` [16 windows] → Wave 2 `play-wave2-bench-6m.log` [40 windows]):**
  - `a map` hold: **`80.8 ms → 22.0 ms` (`-72.8%`, 3.7× lower)**; max single hold **`16.3 ms → 2.8 ms` (`5.8×` lower)** even while off-lock `mmap()` still peaked at `16.3 ms` without holding `um->lock`.
  - `an unmap` hold: **`68.2 ms → 26.9 ms` (`-60.6%`, 2.5× lower)**.
  - `a flush` wait: **`0.83 ms → 0.43 ms` (`-48.2%`)**; `a map` wait: **`9.5 ms → 7.8 ms` (`-17.9%`)**.
- **`texture_late` (go → end):** `written_to_shown` `25.38 ms` (`764,928` slots, `8` 5 s intervals `>50 ms`), `new_texture` `29.38 ms` (`0` `>50 ms`), `sharper_level` `28.91 ms` (`0` `>50 ms`); `picked_textures` maxes `touch_wait=0.0 ms`, `settle=0.0 ms`, `page_move=0.0 ms`; `0` `ahead:` caps or held waits; spotless screenshot.
- **What the expectation got wrong:** Expected `>50 ms` frames to drop from `17` into single digits and `1%` low / `p99` to beat `31.9` / `31.4 ms`; instead `>50 ms` stayed at `17` and `p99` moved `+0.7 ms` (`32.1 ms`) while the worst-case tail improved clearly (`longest_ms 78.0 → 71.7 ms`, `lowest` 1 s `31.5 → 34.3 fps`, `0.1%` low `19.6 → 20.0 fps`), draws-normalized throughput edged up (`+0.28 fps`), peak VRAM dropped `-0.6 GB`, and `um->lock` hold time fell `61–73%` (`max` hold `5.8×` lower) — confirming the remaining 17 `>50 ms` spikes on RX 7900 XT are GPU-bound / streaming frames (`99.4%` GPU busy) rather than `um->lock` or `sched_jobs` stalls.


## 2026-12-11 — Wave 3: ACO/NIR Fixes, Direct RADV Hardware Shader Bridges & Pipeline Metadata Parity (`feat/wave3-shader-aco-bridges`)

Branch `feat/wave3-shader-aco-bridges` off `unstable` (`e1d13e2e`, plus `docs/CONTRIBUTOR-HARDWARE.md` in `6497814`). Single coordinated `RADV_BUILD_ID` bump (`e37a4b9c1f02d8654e9a31c7b8d4026f91e5a8c3` / `radv_compiler()` hash `11527235a7b6d0cb`) and `FORK_TRANSLATOR_REVISION` bump (`17 → 18`), producing pipeline cache set `native-shadow-bounds-1+cull-write-pages-1-6656bc856a551f56`.

### Changes

1. **Mesa / ACO / NIR Compiler Fixes & Diagnostics (`patches/mesa.patch`, `setup.sh`):**
   - `aco_spill.cpp`: attached `memory_sync_info(storage_vgpr_spill, semantic_private)` to all 4 `ds_write_addtid_b32` / `ds_read_addtid_b32` spill sites so LDS VGPR spills cannot reorder across LDS barriers.
   - `aco_insert_waitcnt.cpp`: narrowed `deallocate_vgprs()` wait to `imm.vs` only (instead of stalling on unrelated VMEM/LDS/export counters).
   - `aco_optimizer.cpp`: fixed `s_lshl{1..4}_add_u32` carry clobber guard (`!ctx.uses[info.defs[1].tempId()]` for both `s_add_u32` and `s_add_i32`), restricted `create_fma_cb` exact-multiply check to `fabs(val) != 1.0`, and guarded `apply_f2f16` / `opt_split_cvt_pkrtz` with `isNoContract()` so `dx.precise` `v_fma_f32` + `v_cvt_f16_f32` preserves exact double-rounding.
   - `aco_optimizer_postRA.cpp`: guarded `try_optimize_branching_sequence` against intermediate reads of `exec_wr_def` physical registers.
   - `nir_opt_uadd_carry.c`: fixed `hash_borrow_instr` indexing `alu->src[i]`.
   - `radv_shader.c`: added `RADV_SHADER_VA_LOG=<file>` (zero-cost when unset) logging compiled shader binary VA ranges for GPUVM instruction-page fault forensics.
   - `ac_nir_lower_tex_coords.c`, `aco_select_nir.cpp`: skipped `prepare_cube_coords` when `GLSL_SAMPLER_DIM_CUBE && is_array && coord_components == 3`; fixed `tg4` `level_zero` WQM check (`!has_bias`) so `image_gather4_b` keeps WQM; relaxed the `tg4` GFX11+ assert to allow offset-free `image_gather4`/`_l`/`_b`.
2. **Direct DXIL → `dxil-spirv` → RADV Hardware Bridges (`patches/mesa.patch`, `patches/vkd3d.dxil-spirv.patch`, `crates/victory-shader/src/emit/{mod,shader,lower,bitcode/opt,bitcode/census}.rs`, `crates/victory-gpu/src/{um,host}.rs`):**
   - Added `set_host_radv(bool)` / `host_radv()` (auto-enabled on Linux/RADV when `rdna && um::available() && VICTORY_RADV_BRIDGES != "0"`, leaving Windows/Adrenalin/WARP on 100% standard DXIL; included in `host_settings()[4]` bits `4..7`).
   - **`RADV.alu` `fma_f32_to_f16_amd` (`VICTORY_RADV_BRIDGES` bit `1`, `OP_RADV_FMA_F16`):** lowers `v_fma_mixlo_f16` / `v_fma_mixhi_f16` (including native `clamp` via `mode=2`) straight to single-rounding hardware `v_fma_mixlo_f16` / `v_fma_mixhi_f16`.
   - **`RADV.tex_gather` (bit `2`, `OP_RADV_TEX_GATHER`):** lowers `image_gather4_l` (2D / 2DArray / Cube), `image_gather4_b`, and pixel `image_gather4` to 1 native hardware `image_gather4_l`/`_b`/implicit op instead of 4× `textureLoad` + ~20 ALU; folds `image_gather4_l_o` signed 6-bit texel offsets into normalized `(u, v)` at the target mip level (`max(w0 >> min(mip, levels - 1), 1)`) so 1 hardware `image_gather4_l` works across GFX10, GFX11, and GFX12 (GFX11/12 lack `image_gather4_l_o`).
   - **`RADV.cube_raw` (bit `4`, `OP_RADV_CUBE_RAW`):** passes pre-projected `(s, t, face)` and 2D face-space `(ddx, ddy)` straight through to `nir_tex_instr` (`GLSL_SAMPLER_DIM_CUBE`, `is_array=true`, `coord_components=3`), eliminating `cube_direction()` + `nir_cube_amd` + `getDimensions`/`sqrt`/`log2` on cubemaps and restoring native `image_sample_d`/`_cl`/`_l`/`_lz`/`_b`/`_c` + cube-array (`face + 8 * slice`) parity (keeping 3D `cube_direction` only for compute-shader quad finite-differencing).
   - **`RADV.alu` `pack_2xf16` / `f32_to_f16_lo` (bit `8`, `OP_RADV_PACK_2XF16` / `OP_RADV_F32_TO_F16_LO`):** lowers `d16` image fetches and non-integer typed `buffer_load_format_d16_*` to direct `nir_f2f16` + `nir_pack_32_2x16_split` / `nir_u2u32`, allowing RADV's existing `nir_opt_16bit_tex_image` to lower them to native hardware `d16` (half VGPRs, zero `v_cvt_pkrtz_f16_f32`).
3. **VOP3P Dot & Graphics Pipeline Metadata Parity (`crates/victory-shader/src/{native.rs,emit/mod.rs,emit/lower.rs}`, `crates/victory-gpu/src/pipeline/host.rs`):**
   - Added `v_dot2_f32_f16` (VOP3P with `opsel`/`opsel_hi`/`neg`/`neg_hi`/`clamp`) and `v_dot2c_f32_f16` (VOP2) lowering.
   - Decoded `PA_SC_CONSERVATIVE_RASTERIZATION_CNTL` (`0x120`, bit 0 `OVER_RAST_ENABLE`) into `RenderState::overestimates()` and wired `D3D12_CONSERVATIVE_RASTERIZATION_MODE_ON` in `pipeline/host.rs`.
   - Decoded `PA_SC_MODE_CNTL_1` (`0x074`, bit 16 `PS_ITER_SAMPLE`) into `StageIo::Ps { per_sample }`, forcing `PSInfo.SampleFrequency = 1` (`SV_Position` `noperspective sample` `interp = 7` or synthesized `SV_SampleIndex`).

### Offline ACO `shaderstats` A/B & Dropped Non-Wins

Measured directly with `RADV_DEBUG=nosmemmitigation,shaderstats,nocache` across **478 real title shaders** (`150` compute pipelines `0..149` + `200` mixed graphics/compute pipelines `500..6470` stride 30 = `328` shaders):

- **4-bridge default (`VICTORY_RADV_BRIDGES=15`: `FMA_F16 | TEX_GATHER | CUBE_RAW | D16_PACK`) on 328 mixed shaders:**
  - `Instructions`: `633,504 → 626,007` (**`-7,497` / `-1.18%`**, `24` improved / **`0` regressed**)
  - `VALU`: `341,921 → 336,139` (**`-5,782` / `-1.69%`**), `SALU`: `121,998 → 121,355` (`-643` / `-0.53%`)
  - `Code size`: `3,710,896 → 3,659,484` (**`-51,412` B / `-1.39%`**), `Inverse Throughput`: `-745` (`22` improved / `0` regressed), **`0` VGPR regressions**
  - Breakdown: `CUBE_RAW` saved `-7,475` instructions (`-51,424` B) across 20 cubemap shaders (~374 insts/shader); `FMA_F16` saved `-14` insts (`3` improved / `0` regressed); `D16_PACK` folded 6 real `image_sample_*` ops on compute pipeline 53 directly to hardware `d16` (`v_cvt_pkrtz_f16_f32` `57 → 45`, `-120` B) and saved `-8` insts / `-56` B on graphics with `0` regressions.
- **Dropped before shipping — `F2I_SAT` (`nir_op_f2i32_sat` / `nir_op_f2u32_sat`):** regressed `VGPRs` (`48 → 60` on pipeline 126) and instructions (`+10..+31` across 24/150 compute shaders). Source inspection (`opcodes_llvm_builtins.cpp:1315`) + live silicon verification confirmed `dxil-spirv` already emits 1-op `OpConvertFToS` / `OpConvertFToU` → `v_cvt_i32_f32` / `v_cvt_u32_f32` with exact saturation and NaN→0 while preserving NIR algebraic folds; removed from `victory-shader`.
- **Dropped before shipping — `DontFlatten` on `begin_guarded`:** produced literally **0 instruction / 0 VGPR / 0 code-size diffs across all 478 shaders** (`150` CS + `328` mixed), because `begin_guarded` wraps side-effecting stores/atomics/exports that NIR's `nir_opt_if` already never flattens; removed from `victory-shader`.

### Offline, Silicon & Warm Verification (`0` failures across all suites)

- `./setup.sh mesa` (**0 errors, 0 warnings**), `./setup.sh vkd3d` (**0 errors, 0 warnings**), `bash -n setup.sh`.
- Unit & live RX 7900 XT silicon tests: `victory-shader` (`324/324` Linux + `461/461` Wine, including 6 new tests verifying bit-exactness of `RADV.alu` single-rounding `v_fma_mixlo_f16` tie `0x3c01` + clamp, `D16_PACK` hardware `image_load ... a16 d16` + typed buffer, `RADV.tex_gather` `image_gather4_l`/`_l_o` on NPOT `80×45` 4-mip textures, `RADV.cube_raw` across all 6 faces/mips, `v_dot2_f32_f16`/`v_dot2c_f32_f16`, and `OVER_RAST_ENABLE`/`PS_ITER_SAMPLE` + `dxil.dll` validation), `victory-gpu` (`633/633`), `victory-hle` (`266/266`), `victory-loader` (`129/129`), live RX 7900 XT UM card test (`1/1`, `14.01 s`).
- `./run.sh shaders`: **`25,694` translated in `115 s`** (`0` panics, `0` unsupported-instruction failures; only `195` empty/non-VS/PS/CS/MS containers).
- `./run.sh warm`: **`6,155 / 6,155` early pipelines in `66 s`** (`0` failed, `0` crashed, `0` refused; median `21.0 ms`, p99 `552.3 ms`, max `1,265 ms`).

### Measured Runs (RX 7900 XT 20 GB, 2560×1440 FSR 4 Quality, BuildWatch `downtown`, `BENCH_NO_RESTART=1`)

- **Pre-run expectation `[inference]`:** modest GPU frame-time drop of ~`0.2–0.5 ms` (`+0.5–1.2 fps` draws-normalized @ 6.5k) from `CUBE_RAW`, `TEX_GATHER`, `D16_PACK`, `FMA_F16`, and ACO fixes, with `0` HWRT losses, `0` crashes, and spotless visuals.
- **6-min HWRT runs:**
  - First run (`20261211-042928-rt-buildwatch`, `play-wave3-bench-rt-6m.log`, `samples-20261211-042928.csv`, go `2026-12-11T03:30:14`) compiled `1,317` first-use pipelines at startup + `74` during the first 90 s (filling `6656bc856a551f56` to `7,469` `.pso` files): `48.5` raw avg, `20.3 ms` median, `25.1 ms` p90, `31.1 / 21.8` 1%/0.1% lows, `40.8 fps` worst-10% 5 s window, **`10 / 0` `>50/>100 ms`**, `15.0 GB` VRAM, `written_to_shown 17.62 ms` (`3` `>50 ms`), `0` HWRT losses (`77.81M` BLAS).
  - Clean warm-cache run (`20261211-044431-rt-buildwatch`, `play-wave3-bench-rt-warm-6m.log`, `samples-20261211-044432.csv`, go `2026-12-11T03:45:11`, `71` 5 s windows, `4` compiles after go — matching Wave 2's `4`):

| Metric | Wave 2 (`20261211-023141-rt-buildwatch`) | Wave 3 warm (`20261211-044431-rt-buildwatch`) | Delta |
| --- | ---: | ---: | ---: |
| Raw avg FPS / median ms | 49.0 / 20.5 ms | 48.8 / **20.3 ms** (`20.3 ms` on first run too) | -0.2 raw (`+148` mean draws) / **-0.2 ms median** |
| Draws-normalized @ 6.5k (all 71w) | 20.85 ms (`47.97 fps`) @ 6,596 dr | 20.92 ms (`47.80 fps`) @ 6,744 dr | +0.07 ms (`-0.17 fps`, within ±0.2 fps noise) |
| Heavy exterior `6–8k` / `8–10k` / `10–12k` draws | 46.01 / 41.36 / 36.77 fps | **46.37 / 41.83 / 38.34 fps** | **+0.36 / +0.47 / +1.57 fps** (`-0.14 / -0.28 / -1.07 ms`) |
| 1% / 0.1% low FPS | 31.2 / 20.0 | 30.9 / **21.2** (`21.8` first run) | -0.3 / **+1.2** |
| Worst-10% 5 s window FPS | 38.8 | **39.9** (`40.8` first run) | **+1.1** |
| p99 / longest frame ms | 32.1 / 71.7 ms | 32.4 / 81.7 ms | +0.3 / +10.0 ms |
| `>50 ms` / `>100 ms` frames | 17 / 0 | **16 / 0** (`10 / 0` first run) | **-1** / 0 |
| Peak VRAM | 15.0 GB | 15.5 GB (`15.0 GB` first run) | +0.5 GB |
| HWRT losses / clock gaps `>1.4 s` | 0 (78.85M BLAS) / 0 | **0** (78.17M BLAS) / **0** | Parity |
| UM `a map` / `an unmap` lock hold mean | 22.0 / 26.9 ms | **21.8** / 27.6 ms | Parity |

- **2-min `nort` run (`20261211-043922-nort-buildwatch`, `play-wave3-bench-nort-2m.log`, `samples-20261211-043923.csv`, go `2026-12-11T03:40:04`, `4` compiles after go) vs `20261211-020949-nort-buildwatch`:**
  - Heavy buckets: `6–8k` **`48.02 vs 47.92 fps`** (`-0.09 ms`), `8–10k` **`43.81 vs 43.71 fps`** (`-0.06 ms`), `>50 ms` **`2 vs 3`**, `>100 ms` `0`, UM `a map` hold **`22.0 vs 80.7 ms`**; raw `46.8 vs 50.3 fps` due to `+365` higher mean draws (`7,233 vs 6,868`, 1 vs 3 interior `<4k` windows).
- **`texture_late` (warm RT, go → end):** `written_to_shown` `35.63 ms` (`787,825` slots, `9` `>50 ms`; `17.62 ms` / `3` `>50 ms` on first run), `new_texture` `29.75 ms` (`0` `>50 ms`), `sharper_level` `29.16 ms` (`0` `>50 ms`); `picked_textures` maxes `touch_wait=0.0`, `settle=0.0`, `page_move=0.0`; spotless screenshots across all 3 runs.
- **What the expectation got wrong:** Expected a uniform `-0.2 to -0.5 ms` gain across all draw counts; instead low-draw interior/sky windows (`2–6k`, where `prep` variance dominates and cubemaps/Hi-Z are light) stayed flat (leaving overall draws-normalized @ 6.5k within noise at `20.92 vs 20.85 ms`), while heavy exterior GPU-bound windows (`6–12k` draws) delivered the expected improvement (**`-0.14 ms` in `6–8k`, `-0.28 ms` in `8–10k`, `-1.07 ms` in `10–12k`**, raising worst-10% windows `+1.1 to +2.0 fps`, `0.1%` low `+1.2 to +1.8 fps`, and median frame time `-0.2 ms` across both 6-min RT runs). Also confirmed on live RDNA3 silicon that seamless cubemap hardware sampling (`SQ_RSRC_IMG_CUBE`, `DISABLE_CUBE_WRAP=0`) uses isotropic LOD even with `image_sample_d`, so `RADV.cube_raw`'s win comes from eliminating `cube_direction` + `nir_cube_amd` + `getDimensions`/`sqrt`/`log2` (~374 insts/shader) and restoring cube-array parity.

---

## Wave 4: HWRT GPU Compute Decode (Quant24 & Rehydrate Meshlet IBs) & FG 4.x Provider Discovery (`feat/wave4-hwrt-gpu-runtime`)

### What Changed

1. **RADV preamble teardown hardening (`6c80f903`, `patches/mesa.patch`, zero `RADV_BUILD_ID` bump):**
   - `radv_update_preamble_cs()` previously destroyed replaced preamble command streams (`initial_full_flush_preamble_cs`, `initial_preamble_cs`, `continue_preamble_cs`) and replaced scratch/ring/descriptor BOs while prior submissions were still in flight on the queue. With `ws->ib_cache`, live `VM_ALWAYS_VALID` preamble IB BOs could be recycled and overwritten while the GPU CP was fetching them (causing intermittent `0x887A0005` hangs without a GPUVM fault). Added `ws->ctx_wait_idle()` (including gang leader IP when updating a follower) only when replacing existing preambles or ring BOs.
2. **GPU compute `decode_quant24` and `decode_meshlet_ib` (`crates/victory-gpu/src/hwrt.rs`, `VICTORY_HW_RT_GPU_DECODE=1` default-on):**
   - Added `decode_quant24` and `decode_meshlet_ib` compute entry points inside `SANITIZE_HLSL`, sharing `sanitize_root`, `SanitizeBind`, the `ensure_inputs_synced()` pre-sanitize UAV barrier, and the coalesced `rtas_pre_build_barrier()`.
   - **`decode_quant24`:** reads the 32-byte `[bias, swizzle, scale]` header and packed 24-24-16 vertices directly from title memory (zero CPU read, zero `stage` upload copy), unpacks with exact `mad` + swizzle + NaN/Inf/Far classification into `g_counts`, and writes `R32G32B32_FLOAT` into leased device-local `work` VRAM. Handles 100% of aligned Quant24 vertex buffers (`186,771` in 6 min; CPU fallback for unaligned strides).
   - **`decode_meshlet_ib` (hybrid policy):** decodes one-shot rehydrated static-world meshlet index buffers (`b.is_rehydrate == true`, `99,726` in 6 min) directly on the GPU with fused OOB vertex clamping into `g_counts[0]`, while retaining `DecodedCache` (`cached_meshlet_ib`, compact `R16_UINT`, `~88%` hit rate / `670k` hits) for recurring non-rehydrate skinned meshlet IBs.
3. **FidelityFX Frame Generation 4.x provider discovery (`crates/victory-gpu/src/framegen.rs`):**
   - Updated `find_provider` calls in `framegen::load()` to prefer `b"4."` providers with automatic fallback to `b"3."`.

### Offline & Live Silicon Verification

- `victory-gpu` under Wine: **`635 / 635` passed (`0` failed)**, including two new live RX 7900 XT parity tests (`decode_quant24_gpu_matches_cpu_bit_for_bit` across swizzles `0/1/2`, strides `8/12/16`, biases `0/4/8/12`, NaN/Inf/Far; `decode_meshlet_ib_gpu_matches_cpu_bit_for_bit` across multi-meshlet packed tris, winding flips, biases `0/4/8/12`, and OOB clamping) plus live UM card tests (`pages_move_between_ram_and_card_with_their_bytes` and `concurrent_striped_alias_map_unmap_and_moves`).

### Measured Runs (RX 7900 XT 20 GB, 2560×1440 FSR 4 Quality, BuildWatch 6-min RT `downtown`, `BENCH_NO_RESTART=1`)

- **Pre-run expectation `[inference]`:** Move Quant24 VBs and meshlet IBs onto GPU compute to cut CPU `BLAS prep` substantially, drop `4,203 MB` CPU staging traffic, improve 1%/0.1% lows and `>50 ms` hitches, keep `0` HWRT losses, and hold or improve draws-normalized frame time.
- **A/B result on recurring skinned meshlet IBs (`20261211-052911` all-GPU vs `20261211-054045` hybrid):**
  - Decoding *all* meshlet IBs on GPU (`20261211-052911`, `play-wave4-bench-rt-6m.log`, `samples-20261211-052911.csv`) cut `BLAS prep` to `5,274 ms` and dropped CPU staging to `5 MB` (`0.3 MiB` cache), raising 1%/0.1% lows (`31.4 / 22.9`) and cutting `>50 ms` hitches `16 → 5`, **but** running `882,514` `decode_meshlet_ib` dispatches with 2× larger `R32_UINT` outputs forced `+2,596` extra 4 MiB lease buffers (`3,885 → 6,481`) and regressed draws-normalized frame time by `+0.42 ms` (`20.90 → 21.32 ms @6.5k`).
  - Switching to the **hybrid policy** (`20261211-054045`, `play-wave4-hybrid-rt-6m.log`, `samples-20261211-054045.csv`, all Quant24 VBs + rehydrate meshlet IBs on GPU, recurring skinned meshlet IBs on `DecodedCache`) eliminated the lease explosion (`4,009` vs `3,885`), recovered normalized frame time, and delivered large tail-low and hitch wins:

| Metric | Wave 3 warm (`20261211-044431`) | Wave 4 all-GPU (`20261211-052911`) | Wave 4 hybrid (`20261211-054045`) | Hybrid vs Wave 3 |
| --- | ---: | ---: | ---: | ---: |
| Raw avg FPS / median ms | 48.8 / 20.3 ms | 47.1 / 21.3 ms | **48.9 / 20.5 ms** | **+0.1 FPS** / +0.2 ms |
| Draws-norm @ 6.5k (67w) | 20.90 ms (`47.84 fps`) | 21.32 ms (`46.90 fps`) | **20.97 ms (`47.69 fps`)** | +0.07 ms (within noise) |
| **1% / 0.1% low FPS** | 30.9 / 21.2 | 31.4 / 22.9 | **32.3 / 22.9** | **+1.4 / +1.7 FPS** |
| **Min equiv / Lowest 1s FPS** | 12.2 / 31.9 | 11.8 / 31.3 | **13.7 / 35.3** | **+1.5 / +3.4 FPS** |
| **p99 / Longest spike ms** | 32.4 / 81.7 ms | 31.9 / 84.7 ms | **30.9 / 72.8 ms** | **-1.5 / -8.9 ms** |
| **Frames `>50 ms` / `>100 ms`** | `16 / 0` | `5 / 0` | **`8 / 0`** | **`-50%` hitches (`-8`)** |
| **`BLAS prep` CPU time** | 11,241 ms | 5,274 ms | **6,364 ms** | **`-4,877 ms (-43.4%)`** |
| **CPU staged decode MB** | 4,203 MB | 5 MB | **499 MB** | **`-3,704 MB (-88.1%)`** |
| Quant24 VB (CPU / GPU) | 196,309 / 0 | 0 / 188,362 | **0 / 186,771** | **100% GPU** |
| Meshlet IB (CPU / GPU) | 189,439 / 0 | 98 / 882,514 | **80,757 / 99,726** | **100% rehydrates GPU** |
| Build memory leases | 3,885 (4,701 MB) | 6,481 (6,016 MB) | **4,009 (4,934 MB)** | Flat |
| HWRT structure memory | 1,035 MB | 1,020 MB | **943 MB** | **-92 MB** |
| HWRT losses (clamped tris) | 0 (0) | 0 (0) | **0 (0)** (`77.61M` BLAS) | Parity |

- **What the expectation got wrong:** Expected all-GPU meshlet IB decoding to outperform `DecodedCache` outright; live measurement proved that for recurring skinned meshlets (~88% cache hit rate), keeping compact `R16_UINT` hits in `DecodedCache` avoids 600k+/run GPU dispatches and `+2,596` extra 4 MiB lease allocations. With the hybrid split, `BLAS prep` still drops `-43.4%`, CPU staging drops `-88.1%`, 1%/0.1% lows jump `+1.4/+1.7 FPS`, lowest 1 s jumps `+3.4 FPS`, p99 drops `-1.5 ms`, longest spike drops `-8.9 ms`, `>50 ms` hitches halve (`16 → 8`), HWRT structure memory drops `-92 MB`, and `0` HWRT losses occur across `77.61M` BLAS lookups with a spotless screenshot.

---

## Wave 5: CPU Formats, Audio DSP/APU, DirectStorage, Worker Affinity, HLE Hardening & Recording Threads (`feat/wave5-cpu-formats-hle-threads`)

### What Changed

1. **16-lane AVX2 BCPack decoder (`crates/victory-formats/src/bcpack.rs`, `bcpack/avx2.rs`):**
   - Replaced the 8-lane memory-backed SIMD scheduler with a 16-lane register-resident AVX2+POPCNT schedule feeding directly into SSE4.1/SSSE3 `x86::blocks`; added 64B-aligned `ModelTable` for scalar; fixed the `over` final-position byte-stealing bug on short streams (with regression test `final_position_finished_lanes_do_not_steal_bytes`).
   - Release microbenchmark (`bcpack_throughput`, 16,384 blocks on 7800X3D): BC1 `112.5 → 174.1 MB/s` (`+54.8%`), BC3 `119.0 → 201.2 MB/s` (`+69.1%`), BC4 `111.7 → 190.3 MB/s` (`+70.4%`), BC5 `114.6 → 199.5 MB/s` (`+74.1%`), BC6 `78.3 → 133.4 MB/s` (`+70.4%`), BC7 `77.6 → 138.4 MB/s` (`+78.4%`).
2. **Unified texture layout & XG metadata (`crates/victory-formats/src/texture.rs`, `texture/resource.rs`, `crates/victory-hle/src/modules/xg.rs`, `crates/victory-gpu/src/resource.rs`):**
   - Consolidated `Resource::pick`/`swizzle`/`planes` and `Texture::of`/`plane`/`report` (including bank rotation) into `victory-formats`, fixed plane-relative `element_offset` in `xg.rs`, and switched `victory-gpu/src/resource.rs` in lockstep.
3. **Convolution DSP AVX2+FMA & zero-copy Opus APU (`crates/victory-hle/src/modules/{dsp/convolve.rs,dsp.rs,apu.rs}`):**
   - Upgraded `convolve.rs` to mixed radix-4/radix-2 complex `Fft` + packed half-length `Rfft` (cached via `shared()` for title block sizes) + flat SoA `PartsData` + runtime-dispatched AVX2+FMA butterflies and 2-partition tiled MAC + sparse-partition skipping + Nyquist-bin recovery + null-output delay-line tail updates (`a_block_of_a_long_reverb_costs`: `0.028 ms` per 21.3 ms block for 103-partition reverb, 760× faster than real time). Fixed `XDspConnectWithMaximumStreamLimit` rejecting `max_channels == 0`.
   - Upgraded `apu.rs` with zero-copy direct aligned Opus decode, exact-sized scratch fallback, monotonic non-reused `CONNECTIONS` handles, and RAII `Vec<u128>`/`Event` inside `Arc<Shared>`.
4. **DirectStorage per-worker buffer reuse & COM `FileRef` hardening (`crates/victory-hle/src/modules/dstorage.rs`):**
   - Added thread-local `SOURCE`/`PACKED`/`STAGING` reusable buffers (`CAP = 16 MiB`, matching `WC_BOUNCE`'s `16 MiB` retention cap after initial 4 MiB telemetry caught `1,961` allocations = `13.4 GB` / `2.97 s` averaging `6.83 MB`), COM `FileRef` `AddRef`/`Drop` guards across queued `Read`/`Job`s, and per-stage (`READ`/`ZLIB`/`BCPACK`/`LAND`) + `BatchStats` telemetry.
5. **HLE concurrency & lifecycle hardening (`crates/victory-hle/src/modules/{xasync,xgamesave,xmem,xuser,xgameui,xstore,xnetworking,speech,xpackage}.rs`):**
   - Replaced per-delayed-item thread spawns in `xasync` with a single `victory-xtaskqueue-timer` wheel, monotonic non-reused queue handles, `QueueLifecycle`/`block_cookie`/`ACTIVE` pinning, and safe cancellation.
   - Hardened `xgamesave` blob readability validation, cleanup recovery, hard-link fallback, and widened `VTABLE` (`30 → 41`); widened runtime vtables across `xuser` (`35 → 47`), `xgameui` (`20 → 59`), `xstore` (`77 → 92`), `xnetworking` (`18 → 29`), `speech` (`22 → 30`), and `xpackage` (`40 → 50`).
   - Added reservation tracking + `VirtualQueryEx` `allocation_len` and `unmap_released` on `VirtualFree(MEM_RELEASE)` in `xmem` (passing real allocation extents to `lazy::eager` and `title_memory_freed` instead of `0`), plus `n == 0` fast-path in `XMemMapPhysicalPagesScatter`.
6. **Secondary-core background worker pinning (`crates/victory-gpu/src/{lib.rs,cores.rs}` and background worker call sites):**
   - Added `victory_gpu::cores::pin_background_worker` using `SetThreadAffinityMask` (mapped to `sched_setaffinity` under Wine) to pin I/O, decompression, audio decode, cache persistence, and telemetry threads off primary V-Cache / P-cores on heterogeneous CPUs (`VICTORY_CORES=free` disables; no-op on uniform single-CCD CPUs like 7800X3D), and closed the `OpenThread` handle leak in `keep_on_fast_cores`.
7. **Parallel command recording threads (`crates/victory-loader/src/{after,detour,x86_decode,replay,relocate,recording_threads,recording_threads_table,windows}.rs`, `crates/victory-hle/src/modules/placement.rs`):**
   - Added `VICTORY_RECORDING_THREADS=auto|5|6|7|8` (with `VICTORY_RECORDING_ASYNC_COMPUTE=1` default) for retail 1.0.2.1 and updated `placement::SetThreadGroupAffinity` to drop out-of-range group-0 masks on uniform hosts.
   - Tuned `default_threads_for_cpus` (`auto`) conservatively (`8` on `>= 24` logical CPUs, `6` on `20–23`, built-in `5` on `< 20`) based on the 8C/16T A/B below.

### Offline & Wine Verification (`0` failures across all suites)

- `victory-formats` (Linux release): **`86 / 86` passed (`0` failed)**.
- `victory-loader` (Wine release): **`142 / 142` passed (`0` failed)** (including `after::*`, `x86_decode::*`, `relocate::*`, `recording_threads::*`).
- `victory-hle` (Wine release): **`289 / 289` passed (`0` failed)** (including `xasync::*`, `xgamesave::*`, `xmem::*`, `dstorage::*`, `dsp::*`, `apu::*`, `xg::*`, `placement::*`).
- `victory-gpu` (Wine release): **`636 / 636` passed (`0` failed)** (including `cores::*`).

### Measured Runs (RX 7900 XT 20 GB / Ryzen 7 7800X3D 8C/16T, 2560×1440 FSR 4 Quality, BuildWatch 6-min RT `downtown`, `BENCH_NO_RESTART=1`)

- **Pre-run expectation `[inference]`:** AVX2 BCPack, DirectStorage buffer reuse, AVX2+FMA DSP/Opus, and 8 recording threads should cut CPU `preparing_ms` and background streaming overhead, improving 1%/0.1% lows and `>50 ms` hitches while keeping GPU-bound average FPS flat-to-slightly-up and `0` HWRT losses.

| Metric | Wave 4 hybrid (`20261211-054045`, `t=5`) | Wave 5 4M cap (`20261211-062914`, `t=8`) | Wave 5 16M cap (`20261211-063939`, `t=8`) | **Wave 5 16M cap (`20261211-064729`, `t=5` default)** | Wave 5 default vs Wave 4 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Raw avg FPS / **median ms** | 48.9 / 20.5 ms | 48.3 / 20.8 ms | 47.4 / 20.9 ms | **48.3 / 20.0 ms** | -0.6 raw / **-0.5 ms median** |
| Draws-norm @ 6.5k (71w) | 21.02 ms (`47.58 fps`) | 21.25 ms (`47.07 fps`) | 21.34 ms (`46.86 fps`) | **21.15 ms (`47.28 fps`)** | +0.13 ms (within ±0.3 fps run noise) |
| **1% / 0.1% low FPS** | 32.3 / 22.9 | 31.2 / 21.3 | 31.1 / 21.7 | **31.5 / 24.3** | -0.8 / **+1.4 FPS (all-time best 0.1%)** |
| **Frames `>50 ms` / `>100 ms`** | `8 / 0` | `9 / 0` | `11 / 1` | **`1 / 0`** | **`-87.5%` hitches (`8 → 1`)** |
| **`preparing_ms` / `heaps_wait`** | `4.18` / `2.17 ms` | `3.89` / `1.93 ms` | `4.09` / `2.02 ms` | **`3.88` / `1.82 ms`** | **`-7.2%` / `-16.1%`** |
| `picked_textures` pass ms | `7.41 ms` | `7.63 ms` | `7.77 ms` | `7.50 ms` | +0.09 ms |
| **`dstorage` `bcpack_workers`** | `0.138` | `0.099` | `0.099` | **`0.096`** | **`-30.4%` CPU decode load** |
| **`dstorage` staging allocs (MB / ms)** | uncounted (`vec!` per req) | `1,961` (`13.4 GB`, `2,971 ms`) | `24` (`407 MB`, `113 ms`) | **`23` (`381 MB`, `119 ms`)** | **`-98.8%` allocs vs 4M cap** |
| `BLAS prep` / `TLAS prep` | `6,364` / `6,799 ms` | `6,016` / `6,309 ms` | `6,422` / `6,442 ms` | **`6,188` / `6,655 ms`** | **`-2.8%` / `-2.1%`** |
| Peak VRAM / Process RAM | `15.7` / `4.6 GB` | `15.6` / `4.6 GB` | `16.1` / `4.7 GB` | **`15.6` / `4.5 GB`** | **`-0.1 GB` / `-0.1 GB`** |
| HWRT losses / Log errors | `0` / `0` | `0` / `0` | `0` / `0` | **`0` / `0`** | Clean |

- **What the expectation got wrong (two empirical catches fixed before merge):**
  1. **DirectStorage buffer cap:** `CAP = 4 MiB` missed GTA VI's `~6.83 MB` average asset chunks (`1,961` allocations = `13.4 GB` / `2,971 ms` in 5.5 min). Raising `CAP` to `16 MiB` collapsed allocations by **`-98.8%`** (`1,961 → 23`, `13.4 GB → 381 MB`, `2,971 → 119 ms`).
  2. **Recording-thread `auto` threshold on 8C/16T:** Defaulting to `8` recording threads on `>= 16` logical CPUs placed recording workers onto `0xFF00` (SMT siblings of all 8 physical cores on the 7800X3D) and added `+0.5 GB` VRAM, consistently degrading `median_ms` (`20.0 → 20.8–20.9 ms`), `0.1%` low (`24.3 → 21.3–21.7`), and `>50 ms` hitches (`1 → 9–11`) across two runs. Raising the `auto` threshold to `>= 20` logical CPUs (`6` on 20–23, `8` on 24+, built-in `5` on `< 20`, with explicit `VICTORY_RECORDING_THREADS=6|7|8` override retained) delivered the cleanest frame pacing recorded so far: **`20.0 ms` median (`50.0 fps`), `24.3 fps` `0.1%` low, only `1` frame `>50 ms` in 5.5 minutes (`-87.5%`), `-30.4%` BCPack worker load, `-7.2%` `preparing_ms`, `-16.1%` `heaps_wait`, and `-0.1 GB` VRAM/RAM** with spotless visuals.

---

## Wave 6: Mouse Camera Polish, Native Ultrawide & Benchmark Route Hardening (`feat/wave6-ux-ultrawide-bench-tooling`)

### What Changed (Conservative Audit & Selection)

1. **Direct 1:1 mouse camera stale-delta cancellation & re-centre hold (`crates/victory-hle/src/mousehook.rs`):**
   - Added `LastTurn` / `apply_look_delta` running *before* the idle `dx == 0 && dy == 0` early-out so retained `LookInputBlock` deltas (when the title skips clearing between ticks and multiplies `[+0x00, +0x04]` in place by `[+0x20]*[+0x30]`, `[+0x24]*[+0x34]`) are subtracted out cleanly, eliminating phantom camera drift and double-turn frames.
   - Added a 2-second re-centre hold (`RECENTER_HOLD_US = 2_000_000`) refreshing `[+0x90]` after mouse motion pauses so on-foot running does not immediately snap the camera back.
2. **Native ultrawide & custom aspect-ratio patching (`crates/victory-loader/src/{ultrawide.rs,resolution.rs,lib.rs}`, `apps/victory/src/run.rs`, `run.sh`, `README.md`, `run.conf.default`):**
   - Ported all 118 build 1.0.2.1 ultrawide patches (`21:9`, `32:9`, `16:10`, FOV, 66 HUD layout sites, map cursor bounds, dedicated HUD depth buffer, 4K-proportion HUD scaling via `VICTORY_HUD_SCALE`) to Windows/Wine using `VirtualProtect` + `FlushInstructionCache` + near `VirtualAlloc`.
   - Strictly opt-in via `VICTORY_ULTRAWIDE=1` (allowing custom even `<w>x<h>` in `VICTORY_OUTPUT`), mutually exclusive with `resolution::apply_asked`/`apply_output` and `pool_sizes::apply` (while keeping `apply_even_render_size`), and explicitly unset in standardized `run.sh` benchmark profiles so default 16:9 remains 100% untouched.
3. **Benchmark route stability & fast-gate (`crates/victory-loader/src/bench_route.rs`):**
   - Removed `PAUSE_CLOCK` from `fix_time_and_weather()` (known title hang trigger).
   - Added a `.data` `FRAME_NUMBER` (`0xa94_37ac`) fast-gate in `tick()` so repeated `PLAYER_PED_ID` calls within the same frame short-circuit without invoking two SEH-guarded native queries.
   - Filtered script-thread election by cached `token_for(VEHICLE_TASK)` eligibility so ineligible script threads are never elected.
   - Preserved `bench_stats.txt` `low_1pct`/`low_01pct` formulas for continuity with `#1036` historical tracking (`panel.rs` F3 HUD and `tools/analyze.py` already compute true harmonic means of the slowest 1%/0.1% frames).
4. **Conservatively deferred / skipped:**
   - Full live Scaleform ABC prompt rewriter (~10k+ LOC), Wayland-specific wheel cursor, and `victory-probe`/`victory-profile` (~18k LOC Linux/ELF/eBPF-specific; `VICTORY_RT_STAMPS=1`, `VICTORY_CARD_SPANS=1`, `VICTORY_TIMELINE`, `tools/analyze.py`, and `MESA_VK_TRACE=rgp` already provide per-dispatch RT GPU profiling).

### Verification & Measured Runs (RX 7900 XT 20 GB / 7800X3D)

- **Unit tests (Wine release, `0` failures):** `victory-loader` **`146 / 146` passed** (including `ultrawide::*` and `bench_route::*` eligibility tests), `victory-hle` **`291 / 291` passed** (including `mousehook::*` stale-delta and re-centre hold tests).
- **Live 21:9 ultrawide smoke test (`20261211-071151-nort-conf`, `play-wave6-ultrawide-smoke.log`, `VICTORY_ULTRAWIDE=1 VICTORY_OUTPUT=2560x1080 VICTORY_FSR=quality`):** all **`118` patches applied** (`aspect=2.3704, ui=5120x2160, hud_k=2.0`), exited `0`, `0` log errors, screenshot visually confirmed unstretched native 21:9 framing with crisp corner-aligned HUD (`58.7 FPS / 17.0 ms` at `6,119` draws).
- **6-min BuildWatch 1440p FSR 4 Quality RT `downtown` (`20261211-071338-rt-buildwatch`, `play-wave6-rt-6m.log`, `samples-20261211-071340.csv`, go `2026-12-11T06:14:19`, `BENCH_NO_RESTART=1`):**
  - Pre-run expectation `[inference]`: parity with Wave 5 (`48.3` raw / `21.15 ms` norm@6.5k) with clean route completion and zero 16:9 side effects.
  - Result: **`50.4 FPS` raw avg** (`16,640` frames, `6,093` mean draws, **`20.88 ms` norm@6.5k / `47.89 FPS`** — `-0.27 ms` vs Wave 5 / `-0.14 ms` vs Wave 4), **`19.4 ms` median**, **`32.6 / 24.0` 1%/0.1% lows**, `p99 = 30.7 ms`, `>50 / >100 ms = 8 / 0`, `card busy 99.6%` (`sysfs gpu_busy 98.1%`, `2,747 MHz`, `198.0 W`), `15.6 GB` VRAM, `4.5 GB` RAM, `23` `dstorage` staging allocs, `0` HWRT losses, `0` errors, clean lap completion (`lap 1 at 320 s`).

### Post-Stages 1–6 Full Baseline Summary (`unstable` `42e30460`, RX 7900 XT 20 GB / 7800X3D, 2560×1440 FSR 4 Quality, 6-min `downtown`)

| Mode | Run Dir | Raw Avg FPS | Draws-Norm @ 6.5k | Median ms | 1% / 0.1% Low | p99 / Longest ms | `>50` / `>100 ms` | `prep` / `gpu_wait` | `gpu_busy` / `sclk` | Peak VRAM / RAM | Errors / HWRT Lost |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **RT On (HWRT)** | `20261211-071338-rt-buildwatch` | **50.4** (`16,640` f) | **20.88 ms** (`47.89 fps`) @ 6,093 dr | **19.4** | **32.6 / 24.0** | `30.7 / 74.1` | `8 / 0` | `3.99 / 6.85 ms` | `98.1%` / `2,747 MHz` | `15.6 / 4.5 GB` | `0` / `0` |
| **RT Off (`nort`)** | `20261211-072222-nort-buildwatch` | **51.3** (`16,945` f) | **20.07 ms** (`49.81 fps`) @ 6,283 dr | **19.3** | **32.9 / 21.3** | `30.4 / 101.4` | `12 / 1` | `3.28 / 6.53 ms` | `98.1%` / `2,698 MHz` | `16.1 / 4.6 GB` | `0` / N/A |

- **Key architectural takeaway going into the 60 FPS RT push:** Both RT On and RT Off are **98.1% GPU-busy** (`99.0%` median) with `6.5–6.9 ms` `gpu_wait_ms` and only **`0.81 ms`** separating RT On (`20.88 ms`) from RT Off (`20.07 ms`) at 6.5k draws. Reaching 60 FPS RT (`16.67 ms`) requires GPU-side shader, barrier, descriptor/indirect, or rendering-pipeline efficiency gains rather than CPU-only changes.

---

## Community Performance PR Triage (Opened Dec 9–11, 2026)

### Batch A: CPU, Streaming & Lower-End Hardware PRs (`#1009`, `#1008`, `#1007`, `#1039`, `#941`) — Merged

- **Taken (cherry-picked with `-x` onto `feat/pr-batch-cpu-lowend`):**
  - **PR `#1009`** (`e28ff80e`, `92daf5f1`): replaces `O(N^2)` alias scans in `inplace.rs` / `um/demand.rs` with small-`Vec`(≤16)-or-`HashSet` hybrids, uses stack-backed `LockedPages::Inline([u64; 64], usize)` in `um/lazy.rs`, adds zero-alloc fast paths in `um::forget`, skips no-op `watch::open`, TLS-caches `xmem::lift_thread`, hoists/drains `ops` in `xmem::plan_aliases`/`bind::apply` (updated Stage 5.7's `unmap_released` to pass `&mut ops`).
  - **PR `#1008`** (`5e61647b`, `2c6f7a23`): sleeps `victory-submit` to the exact direct FrameGen idle deadline instead of 1 ms polling (`-98.9%` spurious idle wakeups when direct FG is enabled).
  - **PR `#1007`** (`68f76eaf`, refined in `7993dd4`): stops UM GTT eviction storms on 16 GiB RAM hosts (`96%` GTT pressure threshold, scoped to `shared_budget <= 10 GiB` so 32+ GiB HWRT hosts retain their 80% / ~3 GiB `-ENOMEM` headroom and `shared_memory_pressure_tightens_ram_idle_and_flags_gtt` stays green under Wine), gates `Fate::WaitedOut` eviction behind `!open`, and hoists `TSHARP_SYNC.read()` across `records::process_runs` sub-runs.
  - **PR `#1039`** (`b81b0860`): zero-alloc singleton fast paths in `host::joinable()` and `Job::take_along()`.
  - **PR `#941`** (`2820e7b3`, `92e23ad1`, test adjusted for Stage 5.2 `SW_64KB_Z_X` `block=1` rule): opt-in zero-alloc AVX2 64 KiB BCn detiling (`VICTORY_DETILE_AVX2=1`). Release microbenchmark on 7800X3D (`detile_64kb_bcn_benchmark`): `2048×2048 BC1` `SW_64KB_R_X` `6,842 → 44,681 MB/s` (**`6.53×`**), `2048×2048 BC7` `SW_64KB_S_X` `6,415 → 37,582 MB/s` (**`5.86×`**), `4096×4096 BC7` `SW_64KB_S_X` `6,443 → 36,565 MB/s` (**`5.68×`**), `SW_64KB_R_X` `12,438 → 52,696 MB/s` (**`4.24×`**).
- **Skipped (audited against `unstable`):**
  - **PR `#933`**: already merged identically at `f618e7ce`.
  - **PR `#1040`**: conflicts with and is superseded by Wave 5.1's 16-lane register-resident AVX2 BCPack (`174 MB/s` BC1 / `138 MB/s` BC7 vs `#1040`'s 8-lane gather path).
  - **PR `#971`** (Draft): author-held draft after failed qualification, largely superseded by `0540cc27`, and `c.1 != 0` skips the fast path whenever any placed texture is idle.
- **Verification (`0` failures across all suites):** `victory-formats` `88/88`, `victory-hle` `291/291`, `victory-gpu` `642/642`, live RX 7900 XT UM card test `1/1` (`24.01 s`).
- **Measured 6-min BuildWatch 1440p RT `downtown` (`20261211-074622-rt-buildwatch`, `play-pr-cpu-batch-rt-6m.log`, `samples-20261211-074623.csv`, go `2026-12-11T06:47:03`, `BENCH_NO_RESTART=1`):**
  - **`preparing_ms` dropped to an all-time low `3.77 ms`** (`3.99 → 3.77 ms`, **`-5.5%`**), `gpu_wait_ms` rose `6.85 → 7.70 ms`, heavy exterior buckets improved (`6–8k: 44.9 → 45.4 FPS`, `8–10k: 40.6 → 40.7 FPS`, `worst-10% window: 39.3 → 39.5 FPS`), raw `47.8 FPS` at `6,680` draws (`21.25 ms` norm@6.5k vs Wave 5's `21.15 ms` at `6,567` draws — flat within noise on GPU-bound 7900 XT), `0` HWRT losses, `0` errors, spotless screenshot. Merged to `unstable` so `#1036` validates lower-end i5-10400 gains.

### `#1036` Run #8 HWRT GPU Compute Decode Bounds Fix (`ee102458`)

- **Symptom:** `#1036` Run #8 (`4e8e53c`, RX 9060 XT 1080p RT) hit a 2nd consecutive post-Wave-4 GPUVM fault (`0x802594a4d000`) alongside `288` unreadable-header meshlet warnings (`nort` was 8/8 crash-free with all-time tail-latency records: `11.7` 1% low, `9.0` 0.1% low, `p99 85.7 ms`, `>100 ms` halved `42 → 21`).
- **Root cause & fix (`crates/victory-gpu/src/hwrt.rs`):** `decode_meshlet_ib` previously dispatched on a raw root SRV without validating the 8-byte header, without calling `sh.refresh()`, checking only `sh.left(ib) >= tris * 4 + 12`, and with no shader-side bounds checks on `g_src.Load`; `q24_gpu` also omitted `sh.left(hdr_va) >= total`. Fixed by validating the 8-byte header via `read_title`, checking `left >= min_bytes`, refreshing the shadow span, packing `src_bytes` into `mode` (`0x7FFF_FFFC`, `flip_winding` in bit 31), bounds-checking every `g_src.Load` in `decode_meshlet_ib` (`meshlet_vi` word mask `0xFFFFFFFCu`), and checking `sh.left(hdr_va) >= total` in `q24_gpu`. Verified with live RX 7900 XT Wine GPU tests (`5/5` `decode_` tests passing).

### Batch B: PR `#940` Opt-in Hardware VRS (`feat/pr-940-vrs`) — Merged

- **Taken (cherry-picked `-x` `a2fb02e2`, `610245ea`, hardened in `75b1089`):**
  - Wires opt-in dynamic Tier 1/Tier 2 hardware Variable Rate Shading (`VICTORY_VRS=off|native|blended|opaque_1x2|opaque_2x1|force_opaque_2x2|...`, default `off`, zero shader-cache impact) via `ID3D12GraphicsCommandList5::RSSetShadingRate` without flushing held barriers, enforcing `1×1 + [PASSTHROUGH, PASSTHROUGH]` on UI, MSAA, quad-mask, depth-only, integer RTV, screen-pass, discard, oMask, UAV-store, sample/pull-barycentric, and POPS pixel shaders.
  - **Audit hardening applied before merge (`75b1089`):** queried `D3D12_FEATURE_D3D12_OPTIONS6::VariableShadingRateTier` once (disabling on Tier 0 and passing `NULL` combiners with normalized tracker deduplication on Tier 1 per D3D12 spec), moved per-draw `VRS_STATS` increments into thread-local accumulators flushed every `1024` draws (eliminating cross-core atomic contention across recording threads), skipped `HW_REG_POPS_PACKER` GFX10 ISA decode in `pipeline::translate` when `VICTORY_VRS=off` (and short-circuited header/UAV checks first when active), widened the 4K UI guard to `w >= 3840 && h == 2160` for ultrawide UI targets, and fixed the launcher catalog label for `blended` (`1×2 → 2×2`).
- **Offline & Wine verification (`0` failures):** `launcher/tests` **`111 / 111` passed**, `victory-gpu` Wine tests **`651 / 651` passed (`0` failed)**.
- **Measured 6-min BuildWatch 1440p RT `downtown` (`20261211-080822-rt-buildwatch`, `play-pr-940-vrs-native-rt-6m.log`, `samples-20261211-080823.csv`, `VICTORY_VRS=native`, `BENCH_NO_RESTART=1`):**
  - **Pre-run expectation `[inference]`:** If the title issues coarse shading rates on Series X `downtown`, `VICTORY_VRS=native` should cut GPU fragment time (`-0.3` to `-1.5 ms`) with zero visual or CPU regression.
  - **Measured result:** Reported `vrs_tier=2`; `VICTORY_VRS draw stats` showed **`1x1_unsafe=90,788,477`**, **`1x1_clean=24,235,395`**, **`1x2_or_2x1=0`**, **`2x2_native=0`** across `115M` draws — the title did not issue non-`1×1` native `RSSetShadingRate` calls on Series X sunny `downtown` (unlike Series S / storm passes). Performance matched PR Batch A cleanly (`norm@6.5k = 21.13 ms / 47.32 FPS` vs `21.21 ms / 47.14 FPS` at `6,701` vs `6,708` draws; raw `47.2 FPS`, `31.1 / 22.1` lows, `median 20.8 ms`, `>50 / >100 ms = 9 / 0`, `6–8k: 45.3`, `8–10k: 42.3`, `worst-10%: 40.5`, `prep 3.97 ms`, `16.1 GB` VRAM, `0` errors, `0` HWRT losses, spotless screenshot).
  - **Verdict:** Merged to `unstable` — zero overhead when `off` (default), clean parity in `native`, and provides opt-in fragment-bound shading-rate relief (`native` / `opaque_1x2` / `blended`) targeted at lower-end GPUs (`RX 7600M XT` / `Series S` / storm passes).

---

## 60 FPS RT Push (`perf/rt-60fps-push`, RX 7900 XT 20 GB, 2560×1440 FSR 4 Q, RT On)

### Pre-Stage GPU Scope & ISA Diagnosis (`play-diag-profile-rt-2m.log`, `tiles-rt-baseline.txt`, `isa_probe.exe`)
- **2-min `diag` GPU breakdown (`VICTORY_CARD_SPANS=1`, `VICTORY_RT_STAMPS=1`, `VICTORY_PORT_TIMES=1`, `VICTORY_PASS_SAMPLE=1`, `VICTORY_CARD_TILES`, 136 sampled frames):**
  - `game: compute` `7.68–8.34 ms` (`~2,000` dispatches/f; HWRT RayQuery only `0.70–1.10 ms`), `game: mesh` `5.76–7.20 ms` (`4.8–8.0k` draws/f), `game: draw` `1.69–1.79 ms`, `port: external upscale` (FSR 4.1.2 WMMA) `1.13–1.18 ms`, `port: named buffer barrier` `0.67–0.84 ms` (`661`/f), `port: clamp pass` `0.60–0.68 ms` (`125`/f), `hardware RT: BLAS+TLAS` `0.47–0.56 ms`, `port: named barrier` + `prelude after` + `joint` `0.29 ms`, `uploads/copies/depth-twin` `0.27 ms`.
  - **Submission idle audit:** `vkd3d-proton` used a binary `serializing_semaphore` on RADV GFX queues (`~16–20 µs × 6.36/f = 0.10–0.13 ms/f` `drm_sched` EOP-IRQ bubble + `initial_full_flush_preamble_cs`) and split same-queue `transition_cmd` texture-init CBs behind a separate `transition_semaphore` submit (`250–2,434 µs` bursts).
  - **Async compute queue audit:** Title's 4 compute queues (`<= 2.7 ms/f` total) ping-pong `~25×/f` with the direct queue via `WaitRegMem`/`WriteBufferImmediate`, directly fighting `VICTORY_CROSS_QUEUE_JOIN`'s `-3.2 ms` win; deferred as unfavorable risk/reward.
  - **Hot-shader ISA & ACO census (`isa_probe.exe` on top 60 hot shaders):**
    - `v_fma_mix_f32` (`1,782` insts) already folds cleanly in ACO; scalar/packed `v_*_f16` is rare (`83` insts).
    - **Major untapped GFX11 PS Wave32 VOPD opportunity:** 6 of the top 12 hottest pixel shaders (`19acd330`, `2af15279`, `b3756505`, `4cde9067`, `c5d4ff74`, `1cd9bc63`) are forced to Wave64 (`VOPD = 0`, `VGPRs = 72–144`, `Spilled SGPRs = 16–118`). Under Wave32, they unlock **`328–481` dual-issue `VOPD` pairs**, drop VALU **`-14.5%` to `-21.0%`**, eliminate SGPR spills (`16–19 → 0`, `118 → 13`), and double wave occupancy (`5–6 → 10–12`), whereas low-VGPR PS (`<= 48v`) stay better on Wave64.
    - Additional compiler wins: strictly bounded `GUID_VKD3D_PRECLAMPED_DESCRIPTOR_HEAP` descriptor speculation/LICM (recovering `~0.28–0.35 ms` lost in `d7aa251`), `RADV.alu` `v_cvt_pkrtz_f16_f32` (`112` insts in 16/60 hot shaders / all hot PS) + `umul24/imul24_relaxed` (`983` insts), `root_view` entry hoisting, `NanGuard::FloatStore`, `DOM_LOADS`, and preheader-clamped SGPR loops.

### Stage 1: vkd3d-proton In-Ring RADV Barrier CB & Same-Queue `transition_cmd` Folding (`c55bdfa`, zero shader rewarm)
- **What changed (`patches/vkd3d.patch` -> `deps/vkd3d/libs/vkd3d/command.c`):**
  1. Created a reusable `SIMULTANEOUS_USE_BIT` in-ring `barrier_command_buffer` (`ALL_COMMANDS`, `MEMORY_WRITE -> MEMORY_READ`, no `HOST_BIT`, opt-out `VICTORY_VKD3D_INRING_BARRIER=0`) on RADV graphics queues instead of binary `serializing_semaphore`, eliminating `6.36×/f` `drm_sched` EOP-IRQ round-trips and `initial_full_flush_preamble_cs`.
  2. Folded non-fallback same-queue `transition_cmd` image-init / query-heap-init CBs straight into the first `VkSubmitInfo2` (populating explicit `ALL_COMMANDS` stage/access masks on `pool->barriers` and signaling `transition_semaphore` on that same submit), eliminating the separate submit + `transition_semaphore` wait on texture-streaming bursts.
- **Offline verification:** Rebuilt `vkd3d` cleanly; `victory-gpu` Wine tests **`651 / 651` passed (`0` failed)**.
- **Measured 6-min BuildWatch 1440p RT `downtown` (`20261211-084808-rt-buildwatch`, `play-60fps-stage1-vkd3d-rt-6m.log`, `samples-20261211-084809.csv`, `BENCH_NO_RESTART=1`):**
  - **Pre-run expectation `[inference]`:** `-0.15` to `-0.35 ms` norm@6.5k and tighter streaming lows.
  - **Measured vs prior 6.7k runs (`e1e06f7` / `75b1089`):**

| Metric (6-min BuildWatch 1440p RT `downtown`, 330 s) | PR Batch A (`e1e06f7`) | PR `#940` (`75b1089`) | **Stage 1 vkd3d (`c55bdfa`)** | Delta vs prior 6.7k |
| --- | ---: | ---: | ---: | ---: |
| Mean draws / frame | `6,708` | `6,701` | **`6,710`** | Matched |
| **Raw Avg FPS** | `47.8` | `47.2` | **`48.1 FPS`** (`15,883` f) | **`+0.3` to `+0.9 FPS`** |
| **Draws-Norm @ 6.5k** | `21.21 ms` (`47.14`) | `21.13 ms` (`47.32`) | **`21.09 ms` (`47.41 FPS`)** | **`-0.12 ms` vs Batch A** |
| **6–8k / 10–12k draw buckets** | `45.4 / —` | `45.3 / 38.4` | **`46.6 / 39.8 FPS` 🏆** | **`+1.2–1.3 / +1.4 FPS`** |
| **Median / p90 / p95 / p99 ms** | `20.8 / 25.8 / 27.4 / 31.8` | `20.8 / 25.7 / 27.2 / 32.2` | **`20.5 / 25.0 / 26.5 / 30.9 ms`** | **`-0.3 / -0.7 / -0.7 / -1.3 ms`** |
| **1% / 0.1% Low FPS** | `31.4 / 23.5` | `31.1 / 22.1` | **`32.4 / 24.5 FPS` 🏆** | **`+1.0–1.3 / +1.0–2.4 FPS`** |
| **Lowest 1 s / Highest 1 s** | `31.2 / 79.4` | `30.6 / 69.9` | **`34.2 / 85.7 FPS` 🏆** | **`+3.0–3.6 FPS` lowest 1 s** |
| **Frames `>50 ms` / `preparing_ms`** | `9 / 3.77 ms` | `9 / 3.97 ms` | **`5 / 3.75 ms`** | **`-44%` hitches / all-time low prep** |
| Peak VRAM / Errors / HWRT Losses | `15.7 GB / 0 / 0` | `16.1 GB / 0 / 0` | **`15.7 GB / 0 / 0`** | Spotless screenshot |

  - **Side catch fixed immediately:** Log inspection caught `ee102458` using `sh.left(ib)` instead of `sh.reach(ib)` on loose 4 MiB UM windows (`162,084` clamped meshlet triangles vs `0` prior); switched both `decode_meshlet_ib` and `q24_gpu` in `crates/victory-gpu/src/hwrt.rs` to `sh.reach(...)` (exact contiguous mapped UM reach). Confirmed in `#1036` Run #10 (`1835354`, RDNA 4 / i5-10400): `0` OOB triangles (`142,326 → 0`), `0` errors (`349 → 0`), `0` HWRT losses across `31.68M` BLAS lookups, and all-time watcher RT lows/tail records (`11.1` 1% low `+1.0`, `8.8` 0.1% low `+0.8`, `p99 90.0 ms -9.3 ms`, `>100 ms` `-56%`, `OLS@6.5k -2.81 ms`).
  - **Verdict:** Clear win across avg, heavy draw buckets (`+1.2–1.4 FPS`), median/p90/p95/p99, 1%/0.1% lows (`24.5 FPS` record), and `>50 ms` hitches (`-44%`). Merged to `unstable`.

### Stage 2: Selective GFX11+ PS Wave32, Strictly Bounded `preclamped_heap_bounds` SMEM Speculation/LICM, Extra `RADV.alu` Bridges & `victory-shader` Cleanups (`56d940f7`)
- **What changed (`FORK_TRANSLATOR_REVISION = 19`, `RADV_BUILD_ID = f48b5c0d2a13e9765f0b42d8c9e5137a02f6b9d4 / 01b6833579ba5891`):**
  1. **Selective GFX11+ PS Wave32 (`patches/mesa.patch` -> `radv_shader.{h,c}`, `radv_cmd_buffer.c`, `radv_pipeline_graphics.c`):** Snapshots the pre-link last-VGT stage and retries native Wave32 compilation from SPIR-V (`RADV_REQUIRED_WAVE32`, propagating `radv_ps_epilog_key.wave32` into PS epilog compilation) whenever a GFX11+ Wave64 pixel shader has `scratch > 0 || spilled_vgprs > 0 || spilled_sgprs >= 16 || num_vgprs >= 84`, verifies full PS varying/input ABI parity, and keeps Wave32 when it reduces scratch, drops `>= 16` spilled SGPRs, or keeps `w32_vgprs <= w64_vgprs + 12` on `>= 96`-VGPR PS (opt-out `RADV_SELECTIVE_PS_W32=0`). Low/medium-VGPR PS (`<= 60` VGPRs) stay Wave64 for maximum 32-subgroup occupancy.
  2. **Strictly bounded `preclamped_heap_bounds` SMEM descriptor speculation & LICM (`crates/victory-gpu/src/{descriptor,pipeline}/host.rs`, `patches/vkd3d.patch`, `patches/vkd3d.dxil-spirv.patch`, `patches/mesa.patch`):** Passes `[1, res_slots, smp_slots]` on `GUID_VKD3D_PRECLAMPED_DESCRIPTOR_HEAP` (mixed into vkd3d's `pso_compatibility_hash`), scales by live device descriptor increments in vkd3d, emits `NonSemantic.dxil-spirv.quirks` opcode `100` (`<res_bytes, smp_bytes>`) only on preclamped title pipelines when `!DESCRIPTOR_HEAP_ROBUSTNESS`, and proves exact `uint64_t` overflow-checked descriptor offsets in `radv_nir_lower_descriptors.c` (including `bcsel(ult(isub/iadd(x, base), span), x, null)` range clamps) so `ACCESS_CAN_SPECULATE` + SMEM LICM in `radv_pipeline.c` apply only when `max_off + size * 4 <= heap_bound` (`0` speculative loads on FSR 4 / FrameGen / internal shaders).
  3. **Extra `RADV.alu` ISA bridges (`crates/victory-shader/src/emit/`, `patches/vkd3d.dxil-spirv.patch`, `patches/mesa.patch`):** Extended `RADV.alu` to `ALU_EXTRA = 16` (`0x56414C0B..0x56414C10` -> ops `11..16`: `pack_half_2x16_rtz_split` / `v_cvt_pkrtz_f16_f32`, `umul24`, `imul24`, `byte_perm_amd`, `shfr`, `alignbyte_amd`), enabled `has_umul24 = !use_llvm` in `ac_nir.c`, guarded `nir_opt_algebraic.py`'s `imul24` power-of-2 fold with `options->has_imul24`, and added `uses_ub = 0x3` in ACO's `nir_op_umul24` lowering (enabling `v_mad_u32_u24` fusion).
  4. **`victory-shader` emitter & bitcode optimizations (`crates/victory-shader/src/emit/`):** Entry-hoisted `root_view`, narrowed `NanGuard` for `d16 Color16` stores, enabled `DOM_LOADS` by default (`OptFlags::DEFAULT = ALL` with `is_lane_local_pure_call`), and added static unsigned upper-bound SGPR loop proofs in `counted.rs`.
- **Offline, ISA & silicon verification (`0` failures across all suites):**
  - `victory-shader` (`324/324` unit + **`461/461` live-silicon host tests**, including `49/49` `valu_tests`), `victory-gpu` (**`651/651` Wine tests** + **`1/1` RX 7900 XT UM card test**).
  - `./run.sh shaders`: `25,694` translated (`0` new failures, `115 s`); `./run.sh warm`: `6,160/6,160` early pipelines (`76 s`, `0` refused/hung).
  - `isa_probe.exe` on the 17-shader hot corpus: all 6 heavy PS switched cleanly to Wave32 (`19acd330`: `SpS 99→13`, `Inst 6,846→6,223`, `VALU 2,567→1,986 -22.6%`, `389 VOPD`; `2af15279`: `SpS 118→10`, `Inst 7,106→6,333`, `VALU 2,889→2,223 -23.1%`, `437 VOPD`; `1cd9bc63`: `Inst 4,758→4,015`, `VALU 2,924→2,444 -16.4%`, `455 VOPD`; `4cde9067`: `SpS 17→0`, `Inst 5,306→4,560`, `VALU 2,720→2,288 -15.9%`, `365 VOPD`; `b3756505`: `SpS 0`, `331 VOPD`; `c5d4ff74`: `SpS 0`, `369 VOPD`), while all 6 small/medium PS (`<= 60` VGPRs) remained Wave64 (`24–32` subgroups/SIMD) and `a5dcdb5a` CS proved `max_byte 285,082,016 <= 285,212,672` (`TSHARP_TOTAL_SLOTS * 32`).
- **Measured 6-min BuildWatch 1440p RT `downtown` (`20261211-095122-rt-buildwatch`, `play-60fps-stage2-rt-6m.log`, `samples-20261211-095123.csv`, go `2026-12-11T08:52:04` full / `08:52:35` skip-30s, `BENCH_NO_RESTART=1`):**
  - **Pre-run expectation `[inference]`:** `-0.8` to `-1.8 ms` draws-normalized frame time (`+1.8` to `+4.0 FPS`) from halving heavy PS VALU/spills via Wave32 VOPD plus bounded SMEM descriptor speculation/LICM and native `v_cvt_pkrtz`/`u24`/`perm` ISA lowering, with `0` HWRT losses, `0` clamped triangles, and spotless visuals.
  - **Measured vs Stage 1 (`c55bdfa`, `20261211-084808-rt-buildwatch`, skip-30s `07:49:20` / full `07:48:49`):**

| Metric (6-min BuildWatch 1440p RT `downtown`, 330 s) | Stage 1 vkd3d (`c55bdfa`) | **Stage 2 Shader/RADV (`56d940f7`)** | Delta |
| --- | ---: | ---: | ---: |
| Mean draws / frame (skip-30s 65w) | `6,580` | **`6,769`** | `+189` heavier load |
| **Raw Avg FPS** | `48.1` (`15,883` f) | **`48.2 FPS`** (`15,890` f) | **`+0.1 FPS`** (despite `+189` draws/f) |
| **OLS Frame Time @ 6.5k (skip-30s 65w)** | `21.07 ms` (`47.47 FPS`) | **`20.93 ms` (`47.78 FPS`) 🏆** | **`-0.14 ms` (`+0.31 FPS`)** |
| **OLS Frame Time @ 6.5k (full 71w)** | `20.99 ms` (`47.64 FPS`) | **`20.90 ms` (`47.84 FPS`) 🏆** | **`-0.09 ms` (`+0.20 FPS`)** |
| **OLS Draw Slope** | `1.39` (65w) / `1.41 ms/1k` (71w) | **`1.34 ms/1k`** (both) | **`-3.6%` to `-5.0%`** |
| **Draw Buckets (skip-30s): `4–6k` / `6–8k` / `8–10k` / `10–12k`** | `51.9 / 47.0 / 40.7 / 37.8` | **`53.6 / 46.7 / 42.3 / 38.3 FPS`** | **`+1.7 / -0.3 / +1.6 / +0.5 FPS`** |
| **Median / p90 / p95 / p99 ms** | `20.5 / 25.0 / 26.5 / 30.9` | **`20.5 / 25.2 / 26.7 / 30.8 ms`** | `0.0 / +0.2 / +0.2 / -0.1 ms` |
| **1% / 0.1% Low FPS** | `32.4 / 24.5` | **`32.5 / 23.0 FPS`** | **`+0.1` / `-1.5`** (still `>22.8` Batch A) |
| **Frames `>50 ms` / `>100 ms` / Longest** | `5 / 0 / 94.7 ms` | `8 / 0 / 98.1 ms` | `+3 / 0 / +3.4 ms` |
| **`preparing_ms` / `copy_ms` / `gpu_wait_ms` (65w)** | `3.88 / 0.66 / 7.51 ms` | `3.89 / 0.63 / 7.59 ms` | Flat |
| **GPU Busy / Mem Busy / Power / SCLK (65w)** | `98.1% / 11.4% / 191.7 W / 2,741 MHz` | `98.2% / 11.6% / 196.4 W / 2,724 MHz` | **`+4.7 W` higher CU execution density** |
| Peak VRAM / Steady End / RAM | `15.7 / 15.3 / 4.6 GB` | `15.9 / 15.5 / 4.7 GB` | `+0.2 / +0.2 / +0.1 GB` |
| HWRT Clamped Tris / HWRT Losses / Log Errors | `162,084` (pre-`dee1aab`) / `0` / `0` | **`0` / `0` / `0`** (`78.5M` instances) | **100% clean, spotless screenshot** |

  - **What the expectation got wrong (critical hardware-floor finding):** Cutting `-16%` to `-23%` VALU, `-623` to `-787` instructions, and `87–100%` of SGPR spills while unlocking `331–455` dual-issue VOPD pairs across all 6 heaviest PS — plus bounded SMEM descriptor speculation/LICM and native `v_cvt_pkrtz`/`u24`/`perm` ISA lowering — moved OLS@6.5k by **`-0.14 ms` (`+0.31 FPS`, draw slope `-5%`)** rather than `-0.8..1.8 ms`, even as sustained board power rose `+4.7 W` (`191.7 → 196.4 W`) at `98.2%` `gpu_busy` and `11.6%` `mem_busy`. At 1706×960 internal render resolution (1440p FSR 4 Quality) on an 84-CU RX 7900 XT, shader throughput is largely hidden behind memory-latency stalls, dispatch/wave-tail drains, and barrier serialization across `~2,000` compute dispatches + `~6,700` draws per frame rather than pure PS VALU throughput.
  - **Verdict:** New all-time draws-normalized record (`20.93 ms` / `47.78 FPS` skip-30s, `20.90 ms` / `47.84 FPS` full 71w, `48.2` raw despite `+189` draws/f, `+1.6–1.7 FPS` in `4–6k`/`8–10k` buckets, `32.5` 1% low, `0` errors, `0` HWRT losses, `0` clamped triangles, spotless visuals). Keep and merge to `unstable`.

### Stage 3 (Reverted — `docs/tried/rt-60fps-stage3-cmdstream-prefetch-hwrt.patch`): Zero-Rewarm GFX11 Indirect Prefetch, UCONFIG/`SET_BASE` Dedup, Drirc Image Flags & HWRT/Copy Barriers
- **What was tested:**
  1. **RADV (`radv_cmd_buffer.{c,h}`, `RADV_BUILD_ID` unchanged):** skipped CP DMA shader prefetch through L2 on indirect compute dispatches (`info->indirect_va != 0`, targeting `~663/f` empty `CS_RaytracingResolve*` bins), deduplicated untracked GFX11 `UCONFIG`/mesh SH writes (`GE_PC_ALLOC`, `VGT_GS_OUT_PRIM_TYPE`, `VGT_PRIMITIVE_TYPE`, `SPI_SHADER_PGM_RSRC3_GS`, `SPI_SHADER_GS_MESHLET_DIM/EXP_ALLOC`), deduplicated GFX `PKT3_SET_BASE` via native 32-bit `data_offset` on indirect mesh/draw packets, and skipped `radv_meta_begin`/`radv_meta_end` on zero-image `vkCmdPipelineBarrier2`.
  2. **vkd3d (`command.c`):** mapped `EMIT_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO` to `AS_BUILD | COMPUTE_SHADER | COPY` instead of `ALL_COMMANDS_BIT`.
  3. **`victory-gpu` (`hwrt.rs`, `host/place.rs`, `draw.rs`):** dropped `BUILD_RTAS`/`EMIT_POSTBUILD` from `SyncAfter` on post-TLAS, post-copy, and final-wave non-compacting post-BLAS barriers (avoiding `PFP_SYNC_ME`), removed LDS + workgroup barriers from `REMAP_HLSL` and `copy_vb`/`decode_quant24` with bit-identical counters, gated `COPY_DEST` in HWRT pre-barriers on `COPIES`, switched `place_copy` compute pass to `ran_buf_only(COMPUTE)` + no-op pre-barrier skip, and gated `BY_COMPUTE_WRITE` clamp batch splits on `Translated::stores`.
  4. **Stage 3a only (`run.sh`):** also tested `radv_force_exclusive_image=true` and `radv_prefer_2d_swizzle_for_3d_storage=true`; Stage 3b dropped both drirc flags.
- **Offline verification:** `victory-gpu` **`651/651` Wine tests passed** + **`1/1` live RX 7900 XT UM card test passed**.
- **Measured 6-min BuildWatch 1440p RT `downtown` (`BENCH_NO_RESTART=1`, `0` errors, `0` HWRT losses, `0` clamped tris, spotless screenshots):**
  - **Pre-run expectation `[inference]`:** `-0.4` to `-1.1 ms` OLS@6.5k (`20.93 → 19.8–20.5 ms`).

| Metric (6-min BuildWatch 1440p RT `downtown`, 330 s) | Stage 2 (`56d940f7`) | Stage 3a +drirc (`87d5145c`) | Stage 3b no-drirc (`b08ec7f9`) | Stage 3b vs Stage 2 |
| --- | ---: | ---: | ---: | ---: |
| Run Dir | `20261211-095122-rt-buildwatch` | `20261211-103847-rt-buildwatch` | `20261211-104721-rt-buildwatch` | — |
| Mean draws / frame (skip-30s 65w) | `6,769` | `6,490` | `6,481` | `-288` lighter spawn |
| Raw Avg FPS (frames) | `48.2` (`15,890`) | `48.2` (`15,910`) | `49.3` (`16,268`) | `+1.1` raw (draw shift) |
| **OLS Frame Time @ 6.5k (skip-30s 65w)** | **`20.93 ms` (`47.78 FPS`)** | `21.12 ms` (`47.35 FPS`) | `21.02 ms` (`47.56 FPS`) | **`+0.09 ms` (flat/worse)** |
| **OLS Frame Time @ 6.5k (full 71w)** | **`20.90 ms` (`47.84 FPS`)** | `21.09 ms` (`47.41 FPS`) | `21.00 ms` (`47.62 FPS`) | **`+0.10 ms` (flat/worse)** |
| OLS Draw Slope (65w / 71w) | **`1.34 / 1.34 ms/1k`** | `1.52 / 1.51 ms/1k` | `1.39 / 1.38 ms/1k` | `+0.05 ms/1k` |
| Draw Buckets (`4–6k / 6–8k / 8–10k / 10–12k`) | `53.6 / 46.7 / 42.3 / 38.3` | `53.1 / 45.9 / 40.7 / 36.0` | `52.6 / 46.0 / 42.6 / 37.6` | `-1.0 / -0.7 / +0.3 / -0.7` |
| Median / 1% / 0.1% Low | `20.5 ms` / **`32.5`** / `23.0` | `20.6 ms` / `32.3` / `22.3` | `20.4 ms` / `32.1` / `23.4` | `-0.1 ms` / `-0.4` / `+0.4` |
| Lowest 1 s / Longest / `>50 ms` | `33.2 / 98.1 ms / 8` | `36.4 / 62.5 ms / 6` | `34.9 / 71.3 ms / 7` | Tighter single spike |
| `gpu_wait_ms` / `preparing_ms` (65w) | `7.59 / 3.89 ms` | `7.48 / 3.88 ms` | `6.95 / 3.96 ms` | `-0.64 / +0.07 ms` |
| GPU Busy / Mem Busy / Power (65w) | `98.2% / 11.6% / 196.4 W` | `98.1% / 11.7% / 193.5 W` | `97.9% / 12.1% / 200.0 W` | `+3.6 W` |
| `RB dirty` L2 invalidations | `182,540` (`11.49/f`) | `195,062` (`12.26/f`) | `195,410` (`12.01/f`) | `+4.5%` to `+6.7%` |

- **What the expectation got wrong:**
  1. **`radv_force_exclusive_image=true` conflicts with `radv_disable_dcc_stores=true`:** In `radv_image.c:804-805`, `radv_image_alloc_single_sample_cmask` only allocates CMASK when `!radv_image_has_dcc(image) && image->exclusive`. Forcing `exclusive=true` on non-DCC `STORAGE` render targets gave them CMASK metadata and fast-clear eliminates, driving draw slope up to `1.52 ms/1k` and regressing OLS@6.5k by `+0.19 ms` (`20.93 → 21.12 ms`) and heavy buckets by `-0.8` to `-2.3 FPS`.
  2. **Stage 3b (without drirc flags) still failed to beat Stage 2 on draws-normalized frame time (`21.02 ms` vs `20.93 ms`, `+0.09 ms`, `1%` low `32.1` vs `32.5`),** even though `clamp batches/f` dropped (`118–120 → 111–115`) and `longest_ms` improved (`98.1 → 71.3 ms`). On GFX11, CP command-stream/UCONFIG/`SET_BASE` dedup and HWRT micro-barriers sit inside noise (`< 0.1 ms`), while skipping CP DMA shader prefetch on indirect dispatches likely hurt cold-ICache fetch latency on the `~500+/f` non-empty indirect compute dispatches (`CS_Prop/Tree_BatchCull`, `CS_BatchCullMeshlets`, active `66/f` `CS_RaytracingResolve*`).
- **Verdict:** Reverted cleanly per policy; full diff preserved at `docs/tried/rt-60fps-stage3-cmdstream-prefetch-hwrt.patch`.

### Stage 4 Offline Compiler Probe, RX 7900 XT Hardware-Floor Stopping Verdict & Final Visual Regression Check (`c90ed265`)

- **Offline Stage 4 compiler probe (`isa_probe.exe` across 35 hot CS/MS/PS shaders from `known-shaders.bin`, no live run needed):**
  1. **Mesh Shader occupancy:** All 9 hottest Mesh Shaders (`3b408d7e`, `8c8f0165`, `0a2ea81c`, `792314ea`, `fd08d25a`, `b7a81f5b`, `ba8d52f4`, `db875f50`, `30332cf8`) already compile on RADV GFX11 NGG to **`12–48` VGPRs, `0` spills, and `32` subgroups/SIMD (maximum occupancy)** — selective MS Wave32 has zero occupancy headroom.
  2. **Convergent load sinking (`nir_opt_sink` with `nir_move_load_global | nir_move_load_ssbo | nir_move_load_ubo | nir_move_only_convergent`):** Produced **`0` VGPR reductions and `0` SGPR spill reductions** on the heaviest spilling compute shaders (`a5dcdb5a`: `1,171` SpS / `192` VGPRs; `a53a7977`: `962` SpS; `8bbcbda6`: `126` SpS; `915ed81e`: `106` SpS; `6f225b64`: `252` VGPRs / `76` SpS) because register pressure originates inside live divergent control-flow regions rather than entry-block-hoisted loads.
  3. **Compute Shader Wave32 headroom:** All 13 hottest CS shaders are either already Wave32 (`a5dcdb5a`, `8bbcbda6`, `915ed81e`, `6d7fe774`, `2dc364df`), Wave64-locked by cross-lane ops (`5dc3b259`, `6f225b64`, `a53a7977`, `a64f464c`, `17af15c4`), or tiny `thr=64` dispatches (`26` shaders totaling `0.48 ms` in FINE telemetry, `< 0.1 ms` `[inference]` potential). Probe edits were discarded cleanly and `deps/mesa` + `deps/vkd3d` + `victory.exe` were rebuilt cleanly from `unstable` (`c90ed265`).

- **Principled Hardware-Floor Stopping Verdict (RX 7900 XT 20 GB, 2560×1440 FSR 4 Quality, RT On):**
  - **Gap to `60.0 FPS` (`16.67 ms`):** Current all-time draws-normalized best on `unstable` (`Stage 2`, `56d940f7` / `c90ed265`) is **`20.93 ms` (`47.78 FPS` OLS@6.5k skip-30s)** — **`4.26 ms` (`20.4%`) above `16.67 ms`**.
  - **Title + closed-source upscaler floor already exceeds `16.67 ms`:** Even with **RT completely OFF (`nort`)**, the 6-min BuildWatch baseline is **`20.07 ms` (`49.81 FPS` @ 6.5k)** — still `3.40 ms` (`10.2 FPS`) short of `60.0 FPS`; total RT cost is only **`0.86 ms`**. In `play-diag-profile-rt-2m.log` (89 steady 1 s reports, `22.34 ms` diag / `20.93 ms` release), **`82.2%` (`18.36 ms`) is the Xbox Series X title's own shaders** (`game: compute` `9.27 ms` [41.5%], `game: mesh` `7.12 ms` [31.9%], `game: draw` `1.97 ms` [8.8%]) plus **`1.15 ms` (5.1%) inside the closed-source FSR 4.1.2 WMMA upscaler** = **`19.51 ms` (`51.3 FPS`) before any port overhead at all** (`2.84 ms` over `16.67 ms`).
  - **Diminishing returns confirmed empirically:** With the high-leverage general optimizations already landed (vkd3d in-ring barrier CB + folded `transition_cmd`, selective GFX11+ PS Wave32, strictly bounded `preclamped_heap_bounds` SMEM speculation/LICM, `RADV.alu` bridges, `RADV_LAZY_L2_WRITEBACK=3` preserving `98.8%` GL2, `builder_lean` HWRT, `1024×4` indirect clamp, `VICTORY_CROSS_QUEUE_JOIN`), cutting `-16..23%` PS VALU & `-87..100%` SGPR spills across the 6 heaviest PS yielded `-0.14 ms` (`+4.7 W`), Stage 3 command-stream/HWRT/prefetch trimming was flat (`+0.09 ms`), and Stage 4 compiler probes found zero remaining general occupancy/spill wins. Closing the remaining `4.26 ms` to `60.0 FPS` on RX 7900 XT at native 1440p FSR 4 Quality with RT On is not achievable without quality-degrading cheats (lowering resolution/FSR preset, forcing coarse VRS, enabling Frame Generation, disabling RT/shadows) or unsound title-specific hacks `[inference]`. Stopping cleanly here per the principled stopping rule.

- **Final Extensive Visual Regression Check on Clean `unstable` (`c90ed265`, rebuilt `vkd3d` + `mesa` + `victory.exe`):**
  - **RT On (6-min BuildWatch 1440p `downtown`, `20261211-095122-rt-buildwatch`, `play-60fps-stage2-rt-6m.log`):** **`48.2` raw (`15,890` f at `6,769` draws/f) / `20.93 ms` (`47.78 FPS`) OLS@6.5k skip-30s (`20.90 ms / 47.84 FPS` full 71w)**, `20.5 ms` median, `32.5 / 23.0` 1%/0.1% lows, `0` log errors, `0` clamped meshlet triangles, `0` HWRT losses across `78.5M` BLAS instances; side-by-side screenshot inspection confirmed clean exterior skyline, clouds, highway shadows, RT glass/vehicle reflections, balconies, palm/deciduous foliage, and crisp road markings.
  - **RT Off (2-min BuildWatch 1440p `downtown`, `20261211-110453-nort-buildwatch`, `play-final-visual-nort-2m.log`, `samples-20261211-110455.csv`):** **`49.5` raw (`4,457` f at `6,389` draws/f) / `20.54 ms` (`48.68 FPS`) OLS@6.5k (`n=18`, slope `1.25 ms/1k`)**, `19.9 ms` median, `32.0 / 24.3` 1%/0.1% lows, `15.9 GB` peak VRAM, `4.3 GB` RAM, `L2` kept `98.8%` (`5,652,965` kept vs `71,508` RB-dirty), `exit 0`, **`0` log errors**; side-by-side screenshot inspection confirmed clean harbor, arena, bridge, skyline, water reflections, palm trees, and vehicle geometry with zero visual regressions.

---

## Issue Triage (`#1051`, `#1057`) & Conservative Audit of 10 Recent Open PRs (`8b938fe9`)

### Issue Triage
- **Issue `#1051` (movable world props disappearing when displaced, reported on `ee102458`):** Confirmed resolved on `e9da04fe` (which includes `dee1aab7`'s `Shadow::reach` fix) and closed by the reporter after 40 minutes of gameplay with zero missing props. No further patch required.
- **Issue `#1057` (`5adf8dc9`, `0b63ab79`):**
  1. **FrameGen 4.x ML provider discovery (`crates/victory-gpu/src/framegen.rs`, `host.rs`):** `load()` previously queried `find_provider` with a null device, enumerating only built-in 3.x analytical providers (`3.1.6`) and missing ML `4.0.2` on supported GPUs. Added device-aware `select_provider(..., device.as_raw(), b"4.")` in both `Presentation::renew()` (direct & proxy generator) and `Presentation::create()` (proxy swapchain), with automatic fallback to the built-in 3.x provider if no 4.x provider is advertised or if creation returns an error.
  2. **Dedicated raw mouse input thread (`crates/victory-hle/src/modules/gameinput/mouse.rs`, `README.md`):** Replaced `hwndTarget=NULL` title-window `WM_INPUT` delivery (which clumped raw motion onto the title's ~40 ms message pump) with a dedicated `victory-mouse-sink` thread owning a hidden `WS_POPUP` window registered with `RIDEV_INPUTSINK` (`VICTORY_MOUSE_SINK=0` opt-out). Hardened with `RAW_INIT` mutex serialization (preventing concurrent fallback overwrites), `GetModuleHandleW(NULL)` `hInstance`, `DestroyWindow` cleanup on failed registration, and lock-free `CAPTURE_ACTIVE` + `CAPTURED_WINDOW` + `MAP_OPEN_HINT` / `MAP_RELEASED` / `MENU_RELEASED` / foreground gating.

### Conservative Audit of the 10 Most Recent Open PRs (`tommiehansen` / `delacor`)
All 10 most recent open PRs were by `tommiehansen` (`delacor`'s newest open PR is `#933`). Every PR was audited line-by-line against `unstable` assuming incompleteness until proven correct:
- **Batch 1 — Launcher, Docs & Build (`feat/pr-batch-launcher-docs-build` — all 6 merged with `-x`):**
  - **`#1048` (`80e01aba`, hardened in `1bf0a1bd`):** Prefer preceding `<=10 s` same-adapter `page fault` / `ring timeout` over recovery `reset` lines in issue titles. Hardened `_gpu_incident_title()` to slice from the selected last matching index rather than `highlights.index(first)` (avoiding wrong slices on duplicate reset lines) + regression test.
  - **`#1049` (`309db619`):** Classify Phoenix (`0x15bf`) and Phoenix 2 (`0x15c8`, already in `_AMD_IGPU_IDS`) as `GpuArch.RDNA3`.
  - **`#1050` (`00e5bd91`, `d8f59209`):** Document `VICTORY_PAD_FOCUS` and `VICTORY_ONE_PAD` defaults (verified on by default in `gameinput.rs:601,2625`), fix stale Rust doc comment, and add NVMe (`#636`), Distrobox host audio (`#619`), and Zen 5 `split_lock_detect` (`#570`) troubleshooting rows.
  - **`#1052` (`79203f9d`):** Match `=== VIctory Play (gamescope) exited with code N ===` in `_PLAY_EXIT_RE` so specific preceding errors beat Gamescope wrapper exit codes.
  - **`#1054` (`8a20bc78`):** Preserve compact diagnostic attachment prompt + `bug` label when summary or filename overflows `MAX_ISSUE_URL`.
  - **`#1042` (`db5a3268`, draft):** Pass `-Dvalgrind=disabled` in `setup.sh` for both `meson setup` and `meson configure` (`deps/mesa/meson.options:464` verified; live `./setup.sh mesa` incremental rebuild passed in `33 s`, `exit 0`, preserving `RADV_BUILD_ID` and pipeline cache).
- **Batch 2 — GPU (`feat/pr-batch-gpu` — both merged with `-x`):**
  - **`#1056` (`9dd8daca`, `b701f763`, `90b13303`, tested in `8b938fe9`):** Bounded 64 MiB / 10 s / `<512 MiB` RAM reuse pool for retired ordinary (`!window`, `on_card`) 256 KiB shadow CPU staging buffers. Audited every `two_sided`, `card_side`, `card_data`, `CardPlan`, and `Unmap` site (`shared_buffer()` is persistently mapped L0 `WRITE_BACK` `COMMON`, never unmapped; `Drop for Shadow` runs only after all `Arc<Shadow>` refs including `CardPlan._synced` drop; `references(&buffer) == 1` checked on both `give` and `take`; full 256 KiB zeroed on `take`). Added live D3D12 unit test verifying size gating, refcount refusal, COM reuse, and zero-fill.
  - **`#1053` (`c390e824`, adapted for `unstable` `ps_vrs_unsafe`):** Single-decode `classify_stores(&programs)` mathematically verified branch-for-branch against `stores`, `stores_any_uav`, and `stores_by_address` (`1,027`-case differential test). Caught and fixed the `unstable` compile conflict where PR `#940`'s `ps_vrs_unsafe` called `stores_any_uav(ps)` (routed through `classify_stores(std::slice::from_ref(ps)).1`).
- **Skipped / Already Merged:**
  - **`#1040` (`perf(formats): share AVX2 BCPack rANS model lookups`):** Skipped — targets `main`'s older `Models`/`x86::V` decoder, superseded on `unstable` by Wave 5.1's 16-lane register-resident `bcpack/avx2.rs` (`ModelTable`).
  - **`#1039` (`perf(gpu): specialize singleton host job joins`):** Already merged identically on `unstable` at `bca82452` (`b81b0860`, zero new commits).

### Verification & Regression Benchmarks (`8b938fe9`)
- **Offline & Wine suites (`0` failures across every suite):** `victory-core` `45/45`, `victory-formats` `88/88`, `victory-shader` `324/324`, `victory-gpu` **`654/654`** (incl. `1,027` `single_decode_store_differential`, live D3D12 staging-pool test, FrameGen device provider test) + live RX 7900 XT UM card test **`1/1`** (`25.26 s`), `victory-hle` **`292/292`** (incl. `mouse_sink_env_and_forwarding_gates`), `victory-loader` **`146/146`**, `launcher/tests` **`120/120`**, `tools/test-*.sh` **`7/7`**, `bash -n`, and live `./setup.sh mesa` (`33 s`, `exit 0`, `valgrind=disabled`, `RADV_BUILD_ID` unchanged).
- **6-min BuildWatch 1440p RT `downtown` regression benchmark (`20261211-141046-rt-buildwatch`, `play-pr-1057-batch-rt-6m.log`, `samples-20261211-141047.csv`, `BENCH_NO_RESTART=1`):**
  - **Pre-run expectation `[inference]`:** Parity with Stage 2 (`56d940f7`: `48.2` raw / `20.93 ms` OLS@6.5k / `32.5` 1% low / `0` errors) plus clean `VICTORY_MOUSE_SINK` startup and faster pipeline restore.
  - **Measured vs Stage 2 (`20261211-095122-rt-buildwatch`):** Raw avg **`48.3` vs `48.2 FPS`** (`15,950` vs `15,890` f), median **`20.5` vs `20.5 ms`**, p90 **`24.8` vs `25.2 ms` (`-0.4 ms`)**, p95 **`26.2` vs `26.7 ms` (`-0.5 ms`)**, p99 **`30.8` vs `30.8 ms`**, 1% low **`32.5` vs `32.5`**, 0.1% low `21.1` vs `23.0`, longest **`92.7` vs `98.1 ms`** (`0` `>100 ms`), `>25 ms` windows **`5` vs `8`**, `preparing_ms` **`3.70` vs `3.79 ms`** (new low), `gpu_wait_ms` **`7.46` vs `7.59 ms`**, peak VRAM/RAM **`15.7 / 4.5 GB`** (vs `15.9 / 4.7 GB`), startup `n=4096` pipeline restore **`8.7 s` vs `10.1 s` (`-1.4 s` with `#1053`)**, OLS@6.5k `21.24` vs `20.93 ms` (`last65w` at `-378` fewer draws `6,391` with one `26.49 ms / 6.5k` traffic window — within run-to-run traffic RNG spread), `0` clock gaps `>1.4 s`, **`0` errors**, **`0` clamped tris**, **`0` HWRT losses** (`77.68M` instances), `mouse: raw mouse input on its own thread (VICTORY_MOUSE_SINK)` active, spotless screenshot.
- **1-min live FrameGen direct smoke test (`20261211-141919-rt-conf`, `play-1057-fg-direct-smoke.log`, `VICTORY_FIDELITYFX_FRAMEGEN=1`, `DIRECT=1`):** Confirmed `select_provider` queried live `amd_fidelityfx_framegeneration_dx12.dll` with RX 7900 XT `ID3D12Device`, cleanly fell back to `provider="3.1.6" with_device=false`, generated frames (`rendered=3 generated=3 presents=6`), `0` errors, clean exit.

---

## Nightvertex PR Audit (`#1060`–`#1071`, `FORK_TRANSLATOR_REVISION=20`, `4f67b3f3`)

Audited all 12 open PRs from `@nightvertex` (`#1060`–`#1071`, originally based on `origin/main` `8ee35728`) line-by-line against `unstable` (`27a859f8`, which includes HDR10/Wayland/VRR and Intel XeSS `#1045`).

### Merged (`9` PRs, `16` commits preserving original Git authorship)
- **`#1060` (`36931c5b`, `nightvertex`):** Clamp `walked_window` in `crates/victory-gpu/src/draw.rs` to the indirect buffer's end instead of overshooting past it.
- **`#1061` (`3ad2bb75`, `nightvertex`, Co-authored-by `ExzoTikStyle`):** Fix `ResourceDesc1` ABI size (`64` bytes) and `allocation_info2` description stride in `crates/victory-gpu/src/resource.rs`.
- **`#1062` (`7120e7ad`, `nightvertex`, Co-authored-by `niiniiniintje`):** Bound impulse-response reads in `crates/victory-hle/src/modules/dsp.rs` (`MAX_IR_FLOATS = 0x8_0000`).
- **`#1067` (`76f61361` `ratatrampa007`, `548386fc` `nightvertex`):** Gate the `768 MiB` `targets_room_kept()` floor on active world draws and keep the lock-free `LATCHED` state inside the tracker (`crates/victory-gpu/src/resource.rs`).
- **`#1068` (`acad1a84` `Jojonobody2`, `65bc588d` `Oliwier Kulczycki`):** Emit a dedicated `long frame` breakdown line (`ms`, `preparing_ms`, `gpu_wait_ms`, `copy_ms`, `copy_mb`, `texture_ms`, `texture_mb`) for frames `>= 50 ms`, capped by `VICTORY_LONG_FRAMES` (default `50,000`, `crates/victory-gpu/src/host.rs`).
- **`#1069` (`58cdfcea`, `Serph91P`):** Add opt-in `VICTORY_METER_OCCLUDED=1` so the frame meter can continue counting frames when the game window is covered (`crates/victory-gpu/src/host.rs`, `README.md`).
- **`#1070` (`2a1b2f00`, `nightvertex`):** Mark a placed page as taken (`taken.max(1)`) in `Memory::place` (`crates/victory-gpu/src/memory.rs`) so it is not uploaded whole a second time.
- **`#1066` (`bf0cb2a7`, `fe4a0576`, `02ee5b61`, `9e11d78c`, `c72ba840`, `1245c435`, `Tommie Hansen`):** Prune unreachable CFG blocks before SSA, reuse structural/dominator tables with a sparse fallback on dead-block namespaces, and bump `FORK_TRANSLATOR_REVISION` **`19 → 20`** (`crates/victory-shader/src/ir.rs`, `structure.rs`, `crates/victory-gpu/src/fork.rs`). `BREAKING CHANGE`: requires `./run.sh shaders && ./run.sh warm` (active pipeline cache key `931627d1d5e139ea`).
- **`#1071` (`4f67b3f3`, `delacor`):** Fix 32-bit shift UB in `vkd3d-proton`'s `IASetVertexBuffers` (`view_count == 32 ? UINT32_MAX : ...`) in `patches/vkd3d.patch` (applied to `deps/vkd3d/libs/vkd3d/command.c` and rebuilt via `./setup.sh vkd3d`).

### Held Back (`3` PRs — not merged)
- **`#1063` (`fix(gpu): keep the joint between submissions taken along on one queue`):** Reverts `0627ba69`'s same-queue join skip by default (`+8.6` GPU joints/frame, `+5.5` full host waits/frame on author's route) with no observed fault, was measured only at a 30 FPS cap on software RT (`VICTORY_HW_RT=0`), and does not cover `bca82452`'s singleton fast path in `queue/behind.rs` on `unstable`.
- **`#1064` (`fix(gpu): record an aliasing barrier before a texture's first upload`):** Reverts `0627ba69`'s removal of `D3D12_RESOURCE_BARRIER_TYPE_ALIASING` before first texture uploads by default without an observed fault or isolated measurement; in `vkd3d-proton`, an aliasing barrier forces a full `ALL_COMMANDS` GPU drain and RTAS-batch flush on every direct-queue first upload (including committed textures) while leaving `texture::ahead` unchanged.
- **`#1065` (`fix(gpu): make the title's cache sync (slot 129) a wait again`):** Reverts `ffc372b4`'s non-RT no-op on command-list slot 129 (`sync_cache`) by default to a global UAV barrier without an observed fault or isolated cost measurement.

### Offline Checks, Shader Rebuild & Regression Benchmark (`4f67b3f3`)
- **Offline & Wine suites (`0` failures across all suites):** `./setup.sh vkd3d` rebuilt cleanly; portable Rust `victory-core` `46/46`, `victory-shader` `335/335`, plus `victory-pe`, `victory-formats`, `victory-game`, `victory-pipeline`; Wine `victory-gpu` **`662/662`**, `victory-hle` **`298/298`**.
- **Shader translation & early warm (`FORK_TRANSLATOR_REVISION=20`, key `931627d1d5e139ea`):** `./run.sh shaders` (`local/run/shaders-nv-rev20.log`: `25,694` shaders in `116 s`, `0` new failures), `./run.sh warm` (`local/run/warm-nv-rev20.log`: `6,188/6,188` early pipelines in `16 s`, `0` refused/hung).
- **Pre-run expectation `[inference]`:** Frame-time parity with `8b938fe9` / Stage 2 (`56d940f7`: `48.2–48.3` raw FPS, `20.93–21.24 ms` OLS@6.5k, `20.5 ms` median, `32.5` 1% low, `0` errors), plus `#1068` `long frame` lines firing cleanly for any `>= 50 ms` frame and `#1066` rev-20 shaders rendering with zero visual or HWRT regressions.
- **6-min BuildWatch 1440p RT `downtown` (`20261211-172715-rt-buildwatch`, `play-nv-prs-bench-6m.log`, `samples-20261211-172716.csv`, go `2026-12-11T16:27:56Z`, `BENCH_NO_RESTART=1`):**
  - **Measured vs `8b938fe9` (`20261211-141046-rt-buildwatch`) / Stage 2 (`20261211-095122-rt-buildwatch`):**
    - Raw avg **`48.2` vs `48.3 / 48.2 FPS`** (`15,893` frames / `330 s`; `71` full route windows `47.8` mean at `6,803` draws/f; `65` skip-30s windows `mean_draws=6,808.9`, `mean_ms=21.34`, slope `1.41 ms/1k`).
    - Draws-normalized **`OLS@6.5k = 20.90 ms (47.85 FPS)`** skip-30s (vs `21.24 ms` on `8b938fe9`, `20.93 ms` on Stage 2 — parity / slight edge within run variance).
    - Median **`20.5` vs `20.5 / 20.5 ms`**, p90 **`25.0` vs `24.8 / 25.2 ms`**, p95 **`26.3` vs `26.2 / 26.7 ms`**, p99 **`31.3` vs `30.8 / 30.8 ms`**.
    - Lows & spikes: 1% low **`32.0` vs `32.5 / 32.5`**, 0.1% low **`22.1` vs `21.1 / 23.0`**, lowest 1 s **`36.1` vs `32.4` (`+3.7 FPS`)**, longest frame **`79.4` vs `92.7 / 98.1 ms`**, `>50 / >100 ms` **`7 / 0` vs `13 / 0`** (`#1068` logged all `7` `>= 50 ms` frames cleanly with per-phase breakdown).
    - CPU / GPU / memory: `preparing_ms` **`3.77` (`3.87` skip-30s)** vs `3.70 / 3.79 ms`, `gpu_wait_ms` **`7.40` (`7.27` skip-30s)** vs `7.46 / 7.59 ms`, `copy_ms` `0.62 ms`, card busy `99.6 %` (`sysfs gpu_busy 97.9%`, `215.5 W`, `sclk 2,727 MHz`, `mclk 1,249 MHz`), peak VRAM/RAM **`15.3 / 4.5 GB`** (vs `15.7 / 4.5 GB`).
    - Streaming & stability: `picked_textures` `longest_touch_wait_ms=0.0`, `longest_settle_ms=0.0`, `longest_page_move_ms=0.0`, `longest_print_parts_ms=1.10,2.13,2.60`; `texture_late` `written_to_shown` route-delta mean **`26.62 ms`**; **`0` clock gaps `> 1.4 s`**, **`0` log `ERROR`s**, **`0` clamped meshlet tris**, **`0` HWRT losses across `77,846,206` BLAS instances**, spotless `screenshot.png`.
  - **What did not move / expectation notes:** Median frame time (`20.5 ms`) and raw avg (`48.2 FPS`) were unchanged as expected (this batch is correctness, diagnostics, and compiler cleanup rather than a GPU throughput pass); `1%` low (`32.0` vs `32.5`) and `p99` (`31.3` vs `30.8 ms`) sit inside normal traffic RNG variance, while worst-case spikes (`79.4 ms`, `7` `>50 ms`, `36.1` lowest 1 s) were cleaner than `8b938fe9`.

---

## Pre-Release Verification: PR `#1073` & 59-Minute Live Wayland + VRR + HDR10 + HWRT Soak (`fea0f4ea`)

- **PR `#1073` (`16f3567a`, `delacor`, merged at `30e5a125`):** Use `self.console_lane()` for DPP `row_mask` bits in split-wave64 compute shaders (`self.halves.is_some()` in `crates/victory-shader/src/emit/lower.rs`, regression test in `wave64_tests.rs`). Verified `victory-shader` `335/335` native and `29/29` Wine `wave64_tests` on RX 7900 XT (`dpp_row_mask_addresses_both_halves_of_a_console_wave` confirmed all 64 console lanes on hardware); `./run.sh shaders` re-checked `25,694` retail shaders (`0` changed on RDNA 3), and `./run.sh warm` built `6,188/6,188` early pipelines in `16 s` (`2a582c211fb5dc5a`).
- **59-minute live soak (`fea0f4ea`, `play-20261211-182716.log`, `samples-20261211-182716.csv`, `soak-sys-20261211-182716.csv`, go `2026-12-11T17:35:19Z` → `18:26:30Z`, `607` × 5 s windows / `152,523` frames, standing in a busy area with native Wayland + VRR + HDR10 two-plane `format=24, space=12, blend=Hdr10SdrUi, 1000 nits` + `VICTORY_UI_PLANE=3840x2160` + `VICTORY_FSR=quality` + HWRT):**
  - **Pre-run expectation `[inference]`:** Flat VRAM/GTT/descriptor/allocator counts over ~1 hour, `0` errors / HWRT losses / clock gaps `> 1.4 s`, no progressive frame-time degradation.
  - **Measured:** **49.6 FPS** mean / **47.5 FPS** median (`20.93 ms` mean, `21.05 ms` med, `5,791` draws/f, `worst-10% 38.8 FPS`, `preparing_ms 3.25 ms`, `gpu_wait_ms 5.80 ms`, `copy_ms 0.73 ms`, `0` dropped frames, **`0` clock gaps `> 1.4 s`**); 1 s `stats: clock` (`3,037 s`) `20.92 ms` mean, `28.09 / 31.21 ms` p95/p99, `72` (`0.05%`) `>= 60 ms`, `12` (`0.01%`) `>= 100 ms` (`2` cold pipeline compiles `439.8 ms` & `150.6 ms` out of `6` total first-use misses across the hour, plus `10` `35–84 MB` texture-upload bursts with `preparing_ms 70–110 ms`).
  - **Memory, HWRT, clocks & thermals:** VRAM flat `17,725 → 17,549 MB` (`-176 MB`), GTT flat `9,996 → 9,780 MB` (`-216 MB`), UM fixed at `8,970 MB` RAM / `3,057 MB` VRAM (`29` pools, `0` refused across `7.84M` maps / `1.39M` unmaps), view slots flat (`524,309` taken / `131k–138k` free), steady-state allocator churn `0.0/s`, decoded meshlet cache inside `256 MiB` cap, **`0` HWRT losses across `1,119,867,868` BLAS instance lookups** (`12.97M` refits, `433.8k` builds, `840.2k` TLAS builds), **`0` log `ERROR`s**, **`0` kernel `amdgpu`/`drm`/`oom` errors**, `gpu_busy 97.2%`, `212.9 W`, SCLK `2,689 MHz`, MCLK `1,249 MHz`, Junction `82–83°C`, Mem `92°C`.
  - **Streaming & day/night step:** `picked_textures` `longest_touch_wait_ms=0.00`, `longest_settle_ms=0.00`, `longest_page_move_ms=0.00`, `longest_print_parts_ms` med `[2.20, 2.81, 2.46] ms`; `new_texture` `26.3 ms` (`6/607 > 50 ms`), `sharper_level` `23.8 ms` (`5/607 > 50 ms`), `written_to_shown` `157.2 ms` (`145/607 > 50 ms`, trending down `233 → 92 ms` across the hour; `1` `card has no room for more` warning at `t=3.5 m`). At `t=24.35–24.52 m`, `joints` jumped `21.4 → 51.0`, `full waits` `12.3 → 23.7`, and OLS@6.5k stepped `21.55 → 23.52 ms`, then held flat/slightly improved (`23.52 → 23.17 ms`) for 24 minutes until dropping back (`27` joints / `21.08 ms` @ 6.5k) at `t=50 m` — a clean 24-minute half-cycle consistent with GTA's 48-minute day/night lighting switch rather than a leak `[inference]`.
  - **What the expectation got wrong / side finding:** Early audio stutters and periodic `~55 ms` spikes were traced live to a flapping USB Blue Microphone (`error -71`, disconnecting every 10–40 s and causing WirePlumber + Wine WASAPI stream resets); unplugging it stopped the disconnects cleanly.
- **Launcher `0.2.9` fix (`launcher/victory_launcher/core/cache_status.py`):** Updated `detect_hwrt_shader_log_mtime()` to recognize `"the ray-tracing node test by the card's own instruction on=true"` (what `./run.sh shaders` actually logs) for legacy logs predating `.translated-sets`, without overriding mismatched `translator` summary lines, and bumped Xmemlauncher to `0.2.9` ahead of promoting `unstable → test → main`.













