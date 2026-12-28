# wehavethat

Tells an AI coding agent when it writes a function your repo already has.

It indexes every function in a repo as a vector, on your own machine. When Claude Code adds or rewrites a function that sits close to an existing one, wehavethat shows it that function next to the tool result:

```
wehavethat: this repo may already have what you just wrote.

New: human_bytes (src/report.py:1)
Existing: format_size (src/sizes.py:1)
<the code of format_size>

If the existing function does the same job, use it instead of a second copy, and move it
somewhere shared if you have to. If it doesn't, carry on.
```

It never blocks an edit, and it says nothing when it finds nothing.

Works with Python, TypeScript, JavaScript, Rust and the script part of `.vue` files, on Linux. There is no account, no API key, and your code never leaves your machine.

## Install

You need Rust, a C++ compiler, CMake and libclang. On Arch:

```sh
sudo pacman -S --needed rust cmake clang git
git clone https://github.com/kirin-3/wehavethat
cd wehavethat
cargo install --path .
```

To run the model on the GPU, which should make the first index much faster, build it with Vulkan instead. This build has only been run on a software Vulkan device so far, where it gave the same vectors as the CPU build:

```sh
sudo pacman -S --needed vulkan-headers spirv-headers shaderc
cargo install --path . --features vulkan
```

`cargo install` puts the program in `~/.cargo/bin`, which has to be on your `PATH`.

## Turn it on for a repo

```sh
cd your-repo
wehavethat on
```

The first time, this downloads the model (EmbeddingGemma 2, 310 MB) and reads every function in the repo. You can stop it and run it again, and it carries on where it was. The hooks go into `.claude/settings.local.json`, which is only for you, and they work from the next Claude Code session on. `wehavethat off` takes them out again.

## Commands

| | |
|---|---|
| `wehavethat on` / `off` | Turn the warnings for Claude Code on or off in this repo |
| `wehavethat index` | Read every function that isn't in the index yet |
| `wehavethat scan` | List the functions in the repo that repeat each other |
| `wehavethat check` | Check the changes that aren't committed yet |
| `wehavethat check A..B` | Check what commit B added since commit A, like `main..my-branch` |

`scan` and `check` take `--json`.

## Leaving things out

- Tests, very small functions, and functions that only return a value or raise an error are always left out.
- So is everything git ignores, and every path in a `.wehavethatignore` file in the top folder, which is written like a `.gitignore`.
- To keep one copy on purpose, write the comment `wehavethat: intended` in or right above it.

## How it decides

Two functions are only reported when both of these hold:

1. Their vectors are close. This finds copies with other names and another shape, but it also finds functions that merely look alike.
2. They use the same things: the same outside names, texts and numbers. Rare ones count more than common ones, so sharing `"KB"` says more than sharing `len`.

Functions in the same file, and functions in languages that can't share code, are never compared.

A function that was only moved or renamed in one step isn't new. Neither is code that came from a `git pull`, `checkout`, `merge` and the like, or what you change yourself between two messages. If two sessions work in one folder and it can't be told which of them made a change, neither hears about it.

## How well it works

Measured on [wLib](https://github.com/kirin-3/wLib) (Python and Vue, 14,723 functions outside tests, 12,441 of them big enough to index), on a 4-core 2.8 GHz cloud CPU without a GPU.

Its last 200 commits that touch code add or rewrite 4,328 functions. Checking each commit against what was there before it gave 139 warnings, and reading both functions of each one gave this:

| Warnings | Real copies |
|---|---|
| Exact copies | 22 of 22 |
| Pairs the limits were set with | 48 of 57 |
| Pairs the limits were not set with | 42 of 60 |
| **All** | **112 of 139 (81%)** |

Without the pairs that the limits were set with, it is 64 of 82 (78%). How many copies it misses was not measured, and neither was any other real repo.

| Time | |
|---|---|
| First index of wLib | roughly 2 hours, once, with other work running beside it |
| Hook when nothing changed | 16 ms |
| Hook after one new function | 335 ms (median), 433 ms (slowest) |
| `scan` of all of wLib | 16 s |

With wLib loaded the server uses about 510 MB of memory, 300 MB of which is the model file, which the system can drop when it needs the room.

## What runs, and where things are

The hooks talk to a small server that keeps the model in memory. It starts with a session and stops after an hour without anything to do. If it isn't there or takes longer than 3 seconds, the agent goes on, and a late answer comes with its next step.

- The model and the vectors are in `~/.local/share/wehavethat`. Delete that folder to start over.
- Repos and worktrees share the vectors, so the same code is only read once.

## Tests

```sh
cargo test --release
cargo test --release -- --ignored   # with the real model
```

## License

[GPL-3.0](LICENSE). It covers wehavethat itself, not the code you check with it. The model is [EmbeddingGemma 2](https://huggingface.co/google/embeddinggemma-2) by Google, under Apache 2.0.
