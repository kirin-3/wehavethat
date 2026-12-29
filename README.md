# wehavethat

Claude Code loves writing a function your repo already has. wehavethat catches it in the act and shows it the old one.

It runs on your own machine and indexes every function in the repo. When Claude adds or rewrites a function that's too close to an existing one, this lands next to the tool result:

````
wehavethat: this repo may already have what you just wrote.

New: human_bytes (src/report.py:1)
Existing: format_size (src/sizes.py:1)
```
<the code of format_size>
```

If the existing function does the same job, use it instead of a second copy, and move it
somewhere shared if you have to. If it doesn't, carry on.
````

It never blocks an edit. If it finds nothing, it stays quiet.

It reads Python, TypeScript, JavaScript, Rust and the script part of `.vue` files. Linux only for now. There's no account and no API key, and your code stays on your machine.

## Install

There are no prebuilt binaries, so you build it yourself. On Arch:

```sh
sudo pacman -S --needed rust cmake clang git
git clone https://github.com/kirin-3/wehavethat
cd wehavethat
cargo install --path .
```

If you have a GPU, use the Vulkan build. The first index of a big repo takes about 2 minutes with it, and about 2 hours on a small CPU.

```sh
sudo pacman -S --needed vulkan-headers spirv-headers shaderc
cargo install --path . --features vulkan
```

On other distros you need Rust, a C++ compiler, CMake and libclang, plus the Vulkan headers, SPIR-V headers and `glslc` for the GPU build.

The program ends up in `~/.cargo/bin`, so that has to be on your `PATH`.

## Turn it on in a repo

```sh
cd your-repo
wehavethat on
```

The first run downloads the model (EmbeddingGemma 2, 310 MB) and reads every function in the repo. You can stop it halfway and run it again later, it picks up where it was.

Warnings start with your next Claude Code session. The hooks go into `.claude/settings.local.json`, so only you get them. `wehavethat off` takes them out again.

## Commands

| | |
|---|---|
| `wehavethat on` / `off` | Turn the warnings on or off in this repo |
| `wehavethat scan` | List the functions that already repeat each other |
| `wehavethat check` | Check your uncommitted changes |
| `wehavethat check A..B` | Check what B added since A, like `main..my-branch` |
| `wehavethat index` | Read new functions into the index without turning anything on |

`scan` and `check` also take `--json`.

Try `scan` first if you're curious. It works without Claude Code, and on my own project it found 361 groups.

## Does it work?

Mostly. I tested it on 2 of my own projects: [wLib](https://github.com/kirin-3/wLib), a game manager in Python and Vue with about 12,500 functions big enough to index, and a Discord bot in Rust with about 5,000. Nobody else's code has been measured yet.

**Are the warnings right?** On wLib, about 4 out of 5 times. Replaying its last 200 code commits gave 139 warnings. Claude then read both functions of every pair and judged 112 of them to be real copies.

| Warnings | Real copies |
|---|---|
| Exact copies | 22 of 22 |
| Pairs used to tune the limits | 48 of 57 |
| Pairs not used for tuning | 42 of 60 |
| **All** | **112 of 139 (81%)** |

Leave out the pairs it was tuned on and it's 64 of 82 (78%).

The Rust bot does worse. Its last 97 code commits gave 35 warnings, judged the same way: 19 clear copies, 4 you could argue about, and 12 wrong ones. The wrong ones mostly use the same library calls for different jobs.

And that's after a fix. A third of the warnings used to be trait methods and functions with nothing in them, which are now skipped.

**What does it miss?** Some. In a small test on wLib with 10 existing functions rewritten in a different style, it caught 7. One of the 3 misses was a folder size function that used `os.scandir` where the original had `os.walk`. It gave no false alarms on 5 new functions.

**Does Claude listen?** So far, yes. In 3 short Sonnet sessions, 2 got a warning, and both swapped their copy for the existing function. The third searched the repo first and needed no help. A second copy in one of them, a SHA-256 helper, slipped through without a warning.

One session also moved the old function to a shared file, so expect a diff to sometimes touch files you didn't mention.

## Speed

Both columns are wLib.

| | Ryzen 7 5800X3D, RX 5700 XT | 4-core cloud CPU, no GPU |
|---|---|---|
| First index | 110 s | about 2 hours |
| Hook, nothing changed | 9 ms | 16 ms |
| Hook, one new function | about 37 ms | 335 ms |
| `scan` | 0.8 s | 16 s |

The first new function of a session can take a bit longer (153 ms on the GPU).

A small server keeps the model in memory, about 450 to 580 MB with wLib loaded. 300 MB of that is the model file, which the system can drop when it needs the room.

## How it decides

A pair has to pass two checks:

1. The vectors of the two functions are close. That finds copies with other names and a different shape, but also functions that only look alike.
2. They use the same outside names, texts and numbers. Rare ones count more, so sharing `"KB"` says a lot more than sharing `len`.

It only looks across files, so 2 similar functions in the same file are fine. It also never compares languages that can't share code, or 2 versions of the same Rust trait method, since every type has to write its own.

Code you moved or renamed in one step doesn't count as new. Neither does anything from a `git pull`, `checkout` or `merge`, or what you edit yourself between messages. If 2 sessions work in the same folder and it can't tell who wrote something, neither gets a warning.

## Leaving things out

Tests and tiny functions are always skipped. So are functions that only return a value, raise an error or pass their parameters on to another function. Anything git ignores is left out too.

- To skip more paths, put a `.wehavethatignore` in the top folder. It works like a `.gitignore`.
- To keep one copy on purpose, write the comment `wehavethat: intended` in the function or right above it.

## What it leaves on your disk

The model and the vectors are in `~/.local/share/wehavethat`. Delete that folder to start over. All repos and worktrees share it, so the same code is only read once.

The server starts with a session and quits after an hour of nothing to do. If it's down or takes longer than 3 seconds, Claude carries on without it, and a late warning comes with the next step.

## Tests

```sh
cargo test --release
cargo test --release -- --ignored   # needs the model, run `wehavethat index` once first
```

## License

[GPL-3.0](LICENSE). That covers wehavethat, not the code you check with it. The model is [EmbeddingGemma 2](https://huggingface.co/google/embeddinggemma-2) by Google, under Apache 2.0.
