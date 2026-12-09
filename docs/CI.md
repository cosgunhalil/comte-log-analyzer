# Comte Log Analyzer on CI

After a Unity build on a CI runner, Comte reads the Editor log and writes a job
summary:

- **The verdict:** "1 error", "Crashed in Scene #3", "✅ No problems".
- **The problems:** each different one, worst first, with how often it
  happened and where. On GitHub they also become annotations on the files
  they point at.
- **The build:** what it was, its size, and how much it grew since the last
  build saved from your default branch, with the assets responsible:

  > ### Your build grew by 33.0 MB
  >
  > | Change | Before | After | Asset |
  > |---:|---:|---:|---|
  > | +28.0 MB | 20.0 MB | 48.0 MB | `Assets/Game/Textures/item_0001.png` |
  > | +13.0 MB | — | 13.0 MB | `Assets/Game/Textures/item_0051.png` |

- **Checks** that fail the job: the build grew more than you allow, the log has
  errors, or Unity crashed.

Everything it writes is **redacted**, like saved sessions: an Editor log on CI
carries the command line Unity started with (`-accessToken`, `-password`,
licence serials), user folders and machine names.

Comte needs nothing in your Unity project: it reads the log the build wrote.

## GitHub Actions

```yaml
- name: Build
  run: unity-editor -batchmode -quit -projectPath . -executeMethod Build.Android -logFile build/Editor.log

- name: Comte
  if: always()          # also when the build failed: that's when you want the summary
  uses: cosgunhalil/comte-log-analyzer@v0.1.5
  with:
    log: build/Editor.log
    max-growth: 10MB    # or 5%; leave out for no limit
    fail-on: errors     # or crash, or never (the default)
```

| Input | Default | |
|---|---|---|
| `log` | (required) | The Editor log the build wrote (Unity's `-logFile`). |
| `max-growth` | no limit | Fail when the build grew more than this since the last saved build: a size (`10MB`) or a percent (`5%`). |
| `fail-on` | `never` | Fail when the log has `errors` (errors, exceptions or crashes) or a `crash`. |
| `save-build` | `auto` | Save this build to the history. `auto` saves on pushes to the default branch, so pull requests compare with the default branch's last build. |
| `history-key` | `comte-builds` | Cache key prefix of the history. Use one per platform when a repository builds several (`comte-builds-android`). |
| `redact` | `true` | Set to `false` to write values as they are. |
| `version` | the action's tag | The Comte release to download. |

Outputs: `verdict` (crashed, stopped, errors, warnings, clean), `errors`,
`warnings`, `growth-bytes` (negative when it shrank) and `failed`.

**How the history works.** Saved builds are small redacted files (only the
build's lines of the log). The action keeps them in the Actions cache: it
restores the newest history before reading the log, and after a push to the
default branch it saves the history with this build added. A pull request
restores the default branch's history, so it shows how much the change grows
the build.

**Runners.** Linux and Windows runners. The action downloads the `comte`
command line from the release that matches its tag.

### Getting the Editor log

Comte needs the log as a file. Run Unity with `-logFile <path>` and pass the
same path to `log`.

- **Unity run directly** (self-hosted runners, or your own script): add
  `-logFile build/Editor.log`. This is the tested setup.
- **game-ci `unity-builder`:** it doesn't keep the Editor log as a file by
  default (see [game-ci/unity-builder#740](https://github.com/game-ci/unity-builder/issues/740));
  its orchestrator can collect Unity's logs. This setup hasn't been tested
  with Comte yet.

Sizes only appear after a **clean build**: Unity lists them only when it
rebuilds player data. After an incremental build the summary says so.

## Other CI systems

The same summary comes from the command line. Linux: the `comte` binary in
`comte-vX.Y.Z-linux-x64.tar.gz`; Windows: `comte.exe` in the release zip.

```sh
comte --ci build/Editor.log --history builds/ --save-build --max-growth 10MB --fail-on errors --summary-file comte.md
```

- The summary goes to `--summary-file`, to `$GITHUB_STEP_SUMMARY` when that is
  set, or to standard output.
- Keep `--history` between runs (a cache or an artifact), and pass
  `--save-build` only for builds later ones should compare with.
- **Exit codes:** 0 when every check passed, 2 when a check failed, 1 when the
  log couldn't be read.
