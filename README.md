# wehavethat

Claude Code loves writing a function your repo already has. wehavethat catches it in the act and shows it the old one.

![Claude writes formatAge, wehavethat points at the existing formatRelativeAge, and Claude uses that one](docs/demo.svg)

That's from a real session with Sonnet. The warning only named `formatAge`, but Claude opened the file, found a size formatter in there too, and threw out both of its own.

- It runs on your machine. There's no account and no API key, and your code never leaves it.
- It never blocks an edit, and it stays quiet when it finds nothing.
- It reads Python, TypeScript, JavaScript, Rust and the script part of `.vue` files.

Linux only for now.

## Install

Download it, with a GPU:

```sh
curl -LO https://github.com/kirin-3/wehavethat/releases/latest/download/wehavethat-linux-x86_64-vulkan.tar.gz
tar xzf wehavethat-linux-x86_64-vulkan.tar.gz
install -Dt ~/.local/bin wehavethat-linux-x86_64-vulkan/wehavethat
```

It needs the Vulkan loader: `vulkan-icd-loader` on Arch, `libvulkan1` on Debian and Ubuntu, `vulkan-loader` on Fedora.

No GPU? Leave out `-vulkan` everywhere, then you don't need the loader either. It works the same, but the first index of a big repo can take hours instead of minutes.

Both are for x86-64 CPUs with AVX2 (Intel from about 2013, AMD from about 2015) and distros with glibc 2.34 or newer, like Debian 12 or Ubuntu 22.04. `~/.local/bin` has to be on your `PATH`.

### Build it yourself

This also makes it fit your CPU exactly. On Arch, with a GPU:

```sh
sudo pacman -S --needed rust cmake clang git vulkan-headers spirv-headers shaderc
git clone https://github.com/kirin-3/wehavethat
cd wehavethat
cargo install --path . --features vulkan
```

Without a GPU, leave out `--features vulkan` and the last 3 packages.

On other distros you need Rust, a C++ compiler, CMake and libclang, plus the Vulkan headers, SPIR-V headers and `glslc` for the GPU build.

This one ends up in `~/.cargo/bin`.

## Use it

```sh
cd your-repo
wehavethat on
```

The first run downloads the model (EmbeddingGemma 2, 310 MB) and reads every function in the repo. You can stop it halfway and run it again later, it picks up where it was.

Warnings start with your next Claude Code session. The hooks go into `.claude/settings.local.json`, so only you get them.

| Command | |
|---|---|
| `wehavethat on` / `off` | Turn the warnings on or off in this repo |
| `wehavethat scan` | List the functions that already repeat each other |
| `wehavethat check` | Check your uncommitted changes |
| `wehavethat check A..B` | Check what B added since A, like `main..my-branch` |
| `wehavethat index` | Read new functions into the index without turning anything on |

`scan` and `check` don't need Claude Code, and both take `--json`. Start with `scan` if you're curious what's already in there.

## Why I made another one

There are good tools for this already. But I wanted one that finds copies even when they're written differently, warns by itself while Claude works, and reads `.vue` files, because wLib's whole UI is Vue. I couldn't find one that does all of that.

| Tool | Compares meaning with vectors | Warns by itself while the agent works | What was missing for me |
|---|---|---|---|
| [twin](https://github.com/Anggel7x/twin) | Yes, local | Yes | No Rust or `.vue`, doesn't see edits made through Bash, always names a closest match |
| [Slopo](https://github.com/rafal-qa/slopo) | Yes, API or local | No, you run a skill | No `.vue` |
| [Deslop](https://github.com/Nimblesite/Deslop) | Optional, through Ollama | No, the agent is told to call it | The agent has to remember, and no `.vue` |
| [seenit](https://github.com/arjunmukeshh/seenit) | No, compares structure | Yes, before a write | Finds copies but not rewrites, and only checks writes over a dozen lines |

Only twin was tried out. The rest comes from their READMEs in December 2026, so check them yourself, they may have changed.

They also do things wehavethat can't. twin stops an exact copy before it's written, the other 3 know a lot more languages, and none of the 4 is tied to Linux.

## Does it work?

When it warns, mostly yes. But it also misses a lot.

**Are the warnings right?** I replayed the history of 3 projects: 2 of my own, and [hoppscotch](https://github.com/hoppscotch/hoppscotch), which I have nothing to do with. Claude read both functions of every warning to judge if they were real copies.

| | [wLib](https://github.com/kirin-3/wLib) | hoppscotch | A Discord bot |
|---|---|---|---|
| Language | Python and Vue | TypeScript and Vue | Rust |
| Functions in the index | about 12,500 | about 6,000 | about 5,000 |
| Code commits replayed | 200 | 200 | 97 |
| Warnings | 139 | 233 | 35 |
| Real copies | **112 (81%)** | **146 (63%)** | **19 (54%)** |
| You could argue about it | not counted apart | 42 (18%) | 4 (11%) |

One hoppscotch commit copied a whole folder of components and gave 102 of its warnings. Without it, 56 of 131 are real copies (43%) and 38 more are arguable. Those are mostly the same code for REST and GraphQL, or for users and teams.

The wLib number flatters it a bit, because the limits were set with some of those pairs. Without them it's 78%. I also fixed 2 kinds of false alarms in the bot before counting.

That table is from before wehavethat could look at parts of a function. It now also warns when a few lines inside a new function repeat a whole existing one, and when 2 functions mean nearly the same but use other texts. On the same commits that adds 130 warnings, and they're less reliable:

| Added by that | wLib | hoppscotch | A Discord bot |
|---|---|---|---|
| Warnings | 51 | 48 | 31 |
| Real copies | **29 (57%)** | **20 (42%)** | **13 (42%)** |
| You could argue about it | 17 (33%) | 17 (35%) | 7 (23%) |

I set the limits for it while looking at commits from all 3, so expect a bit worse in your repo.

**Does Claude listen?** Yes, every time so far. I gave Sonnet 25 small tasks in wLib and hoppscotch, each one needing something the repo already had. It got a warning in 8 of them, and all 8 times it dropped its own version and used the existing code.

My favorite: it searched wLib for a function that cleans up folder names, opened the file that has one, and still wrote its own. Then the warning came, and it used the old one.

In 7 of those 8 it also moved the old function to a shared file, so expect a diff to touch files you didn't mention.

**What does it miss?** More than I'd like. In the last 12 of those sessions, 10 wrote something the repo already had, and only 3 got a warning. Looking at parts of functions didn't change that number.

It has a hard time when the same job is done in a very different way. wLib reads the command of a `.desktop` file character by character, for example, and Sonnet did it with `shlex`.

It does better on whole functions. I had 10 from wLib rewritten in a different style, and it caught 7.

So it's a safety net with holes in it. Don't count on it to find everything.

## Speed

Measured on wLib:

| | Ryzen 7 5800X3D, RX 5700 XT | 4-core cloud CPU, no GPU |
|---|---|---|
| First index | 110 s | about 2 hours |
| Hook, nothing changed | 9 ms | 16 ms |
| Hook, one new function | about 37 ms | 335 ms |
| `scan` | 0.8 s | 16 s |

Comparing the parts of a function takes longer, but it only happens when the function uses most of what another one does. With 2 new functions in one go, one of them like that, a hook took about 107 ms on the GPU. With no GPU and only 4 cores of that Ryzen it took 2.3 s.

The first new function of a session can take a bit longer (153 ms on the GPU).

A small server keeps the model in memory, about 450 to 580 MB with wLib loaded. 300 MB of that is the model file, which the system can drop when it needs the room.

## How it decides

A pair has to pass two checks:

1. **The code is close in meaning.** Each function is turned into a vector, and the vectors are compared. That finds copies with other names and a different shape, but also functions that only look alike.
2. **They use the same things.** The same outside names, texts and numbers. Rare ones count more, so sharing `"KB"` says a lot more than sharing `len`.

If a new function isn't like any other, the same goes for the parts of it: a few statements in a row that could be a function of their own. A part has to cover most of what the existing function uses.

Some pairs are never compared: functions in the same file, functions in languages that can't share code, and 2 versions of the same Rust trait method, since every type has to write its own.

It also has to be new. Code you moved or renamed in one step doesn't count, and neither does anything from a `git pull`, `checkout` or `merge`, or what you edit yourself between messages. If 2 sessions work in the same folder and it can't tell who wrote something, neither gets a warning.

## Leaving things out

Tests and tiny functions are always skipped. So are functions that only return a value, raise an error or pass their parameters on to another function. Anything git ignores is left out too.

- To skip more paths, put a `.wehavethatignore` in the top folder. It works like a `.gitignore`.
- To keep one copy on purpose, write the comment `wehavethat: intended` in the function or right above it.

## What it leaves on your disk

The model and the vectors are in `~/.local/share/wehavethat`, shared by all your repos and worktrees. The same code is only read once.

The server starts with a session and quits after an hour of nothing to do. If it's down or takes longer than 3 seconds, Claude carries on without it, and a late warning comes with the next step.

To get rid of everything, run `wehavethat off` in each repo, then:

```sh
cargo uninstall wehavethat
rm -r ~/.local/share/wehavethat
```

## Tests

```sh
cargo test --release
cargo test --release -- --ignored   # needs the model, run `wehavethat index` once first
```

## License

[GPL-3.0](LICENSE). That covers wehavethat, not the code you check with it. The model is [EmbeddingGemma 2](https://huggingface.co/google/embeddinggemma-2) by Google, under Apache 2.0.
