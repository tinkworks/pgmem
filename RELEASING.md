# Releasing

A release is started by hand: run the `Release` workflow on `main` (Actions, Release, Run workflow, or
`gh workflow run release.yml`). It tags a commit that is already on `main`, exactly as it is, builds the binaries,
makes the GitHub release, publishes the workspace's eight publishable crates on crates.io, and opens a pull
request that moves `main` to the next version. Nobody runs `cargo publish` by hand, and no crates.io token is stored
anywhere. Merging a pull request never releases anything.

This file and `.github/workflows/release.yml` are adapted from the tinkworks/rust-build new-tool template for
pgmem's 8-crate workspace (all workspace crates except `pgmem-conformance`) and seven binary targets; change them
here for those shapes.

The workflow reads GitHub and writes to it; [release-plan](https://github.com/tinkworks/release-plan) makes its
decisions, at the version `main`'s `ci/tools.txt` pins (0.4.5 or later): `gather` the lock, tag and CI facts
from GitHub, `lock` what to do about a lock, `pick` which commit to release, `bump --open-pr` the workspace version
`main` moves to and its pull request, and, in `ci.yml`, `scope` whether the bump pull request only moves versions.
Publishing the crates is `scripts/publish.sh`, which uses one short-lived crates.io trusted-publishing token. Its
README says exactly what each one answers.

## Who decides

Whoever maintains the tool, a person or an agent, releases without asking once both are true:

- **It is ready.** `ci` is green at the commit that will be released, and someone who didn't write the changes has
  reviewed everything since the last release and found nothing blocking.
- **It has proven its value.** It ran on a real repository, and whoever releases can show what it caught or how
  much time it saved. For a version that is only faster, that is the measured gain, with everything else unchanged.

Before dispatching, read the summary of the newest `Consumers` run on `main` (Actions, Consumers; every night, or
Run workflow). It runs pgmig's corpus and mek's `*_on_test_backend` tests, both at their `main`, on this pgmem:

- **Newly failing:** a regression to fix first, or a change to explain in CHANGELOG.md. The release runs the same tests
  and refuses to tag while one newly fails, unless you give `consumers` with the reason.
- **Newly passing:** for CHANGELOG.md. For pgmig, these are the lines to delete from its
  `corpus/pgmem_known_failures.txt` when it takes the release.

The owner decides everything else: a crate's first publish, secrets, repository settings and licenses.

## The version

`main` always carries the next version: the one the next release will have. After each release, the bump pull
request raises it to the next patch version. A pull request that breaks something a caller relies on (an answer,
a flag, an exit code) raises the middle number itself, in the same pull request; the bump keeps a version that is
already higher. A release refuses when `main`'s version is not above the highest tag (for example right after
an older release whose bump was not merged): raise the version first, then dispatch again.

## What a release does

1. **It picks C.** C is the newest commit of `main` whose own CI run, the `ci.yml` run of the push that made it,
   passed: the latest attempt of that run, at exactly that commit. A run started by hand doesn't count, and
   neither does a cancelled run (a newer push replaced it). If the tip's run hasn't finished, the release waits
   for it, up to 45 minutes, and refuses if it still hasn't (dispatch again once it has). So `main` may be red at
   its tip: the release takes the last commit that was green on its own. The release refuses a C more than 10
   commits or 24 hours behind the tip, unless you give `override` with the reason; the repository variables
   `RELEASE_MAX_COMMITS` and `RELEASE_MAX_HOURS` change the limits. Give `require` with the full SHA of a commit
   of `main`, such as a security fix, and the release refuses a C that isn't it or after it. C's version has to
   be above every tag. The release notes list the merges after C that are left out.
2. **It takes the lock.** The lock is the branch `release-in-progress`, on a commit of its own: a child of C,
   with C's files, whose message names the run (`release lock: run <id>`). Creating it fails if it exists, so only
   one release runs at a time. Every later job but `consumers`, which only tests, first checks that its run still
   holds the lock, and stops if not.
   A lock that is there already is first put to `release-plan lock` (see "When a release fails").
3. **It checks C again, under the lock**, with `pick` on C alone and the tags GitHub has then. If a newer release
   went out in the meantime, the run deletes its lock and stops.
4. **It builds** the seven binary archives (Linux gnu and musl on x86_64 and aarch64, macOS on x86_64 and
   aarch64, Windows on x86_64), and packages every publishable crate from its `.crate`. Meanwhile it runs pgmig's
   and mek's tests on C (`consumers.yml`).
5. **It tags C** `v<version>`, with the App's token, then makes the GitHub release. The tag is annotated
   `release: run <id>`: on GitHub a job can push a tag and still fail, so only the tag says which run released a
   version, and a later run asks it.
6. **It publishes the workspace's eight publishable crates** (`pgmem-types`, `pgmem-ir`, `pgmem-parse`,
   `pgmem-catalog`, `pgmem-storage`, `pgmem-exec`, `pgmem-wire`, `pgmem`) on crates.io through `scripts/publish.sh`.
   Crates whose version is already there are skipped, so a rerun is safe.
7. **It opens the bump pull request** from the branch `release-bump`, written on `main`'s tip as it is then.
   `release-plan bump` moves the workspace version to the higher of `main`'s and the released one's next patch
   (`workspace.package.version`, the `=X.Y.Z` pins in `[workspace.dependencies]`, every own `Cargo.lock` entry, and
   README pins written `<name>@X.Y.Z` below the version just released) and runs `scripts/changelog_cut.py`, which
   moves the Unreleased entries that CHANGELOG.md has at C under the released version; entries merged after C stay
   under Unreleased. An entry that `main` changed after C ends up in both sections, as `main` has it under
   Unreleased and as released under the version, with only a warning in the `bump` job: before merging the bump,
   trim the Unreleased copy to what is new. If a pull request with a changelog entry merges while the bump is open,
   re-run the run's `bump` job: git can merge that entry into the released section without a conflict. The bump's
   `ci` checks only that the diff moves versions and the changelog (`release-plan scope`, run from `main`'s pin), so
   it can merge while `main` is red; anything else in it, or a `main` whose release-plan has no `scope`, gets a full
   CI run.

The lock stays until `main` carries a version above the released one. Merge the bump pull request; the next
dispatch sees that and deletes the lock. A release whose bump changes nothing deletes it at once.

## When a release fails

Each run's summary says what it did. A failure before the tag deletes the lock, and nothing is out. A failure
after the tag keeps the lock, and the next dispatch finishes that release before anything else.

A failed job deletes its run's lock only when `release-plan lock`, asked as another run would ask, says
`delete`: when the version has no tag, or its tag names another run and `main` is past that version. A tag that
names the run keeps the lock. A dispatch that finds another run's lock asks `lock` too, and does what it says:

| The lock | The dispatch |
| --- | --- |
| A run that hasn't finished, or can't be read, or a lock that names no run | Refuses |
| A finished run, and its version has no tag | Deletes the lock and releases |
| A finished run, its tag names it, and it failed | Re-runs that run's failed jobs, and refuses |
| A finished run, its tag names it, it succeeded, and `main` isn't past its version | Re-runs its `bump` job, and refuses |
| A finished run, its tag names it, it succeeded, and `main` is past its version | Deletes the lock and releases |
| A finished run, its version's tag names another run, and `main` is past that version | Deletes the lock and releases |
| A finished run, its version's tag names another run and `main` isn't past it, or names no run | Refuses: a person finishes that release, then deletes the lock |

- **"another release took the lock first" or "holds the lock and is in_progress":** a release is running. Wait for
  it, then dispatch again.
- **A failure in `app`:** this run locked nothing. It wasn't from `main` (GitHub refuses the job), or the App's key
  is missing or doesn't work (step 2 of "Setting up a new tool"). Fix that and dispatch again, from `main`. A re-run
  of all jobs whose first attempt left a lock still has that lock: the next dispatch deals with it (the table above).
- **A failure in `consumers`:** its summary lists the tests of pgmig or mek that newly fail on C, or says why it can't
  tell (a consumer whose `main` doesn't build on its own pgmem, the network). Nothing is out and the lock is gone. Fix
  `main`, or dispatch with `consumers` and the reason.
- **A failure before the tag** (in `pick`, `build`, `package`, or `release` before its tag step): nothing is
  out and the lock is gone. Fix the cause and dispatch again; re-running that run's jobs stops at once, since it
  no longer holds the lock. Without a tag, the version is free.
- **No green commit within the limits:** fix `main`, or dispatch with `override` and the reason.
- **"the tip's own CI run hasn't finished":** it was still running after 45 minutes. Dispatch again once it
  finishes.
- **"isn't above the highest tag":** C's version was released already. The bump pull request of that release
  hasn't merged: merge it, or raise the version on `main`.
- **A failure after the tag** (the GitHub release, crates.io or the bump): the version is out, or partly. Re-run
  the failed jobs of that run (`gh run rerun <run id> --failed`), or dispatch again, which does the same. The tag
  step counts a tag that names its run as done, a published GitHub release keeps its files as they are, an
  unpublished one is made anew (delete a draft left by the stopped run), and crates.io skips a version it has.
- **The bump pull request conflicts, or `main` moved under it:** re-run that run's `bump` job, or dispatch again,
  which does it while the lock is held. It is written again on the new tip.
- **A runner died, or a run was cancelled:** the next dispatch finds the finished run's lock. Without its tag, it
  deletes the lock and goes on; with a tag that names that run, it re-runs that run's failed jobs and stops.
- **A run older than 30 days can't be re-run.** If it holds the lock with its tag: make the missing parts by hand
  (the GitHub release, `cargo publish` by the owner, the bump), then delete `release-in-progress`.
- **`release-in-progress` isn't a lock this workflow made:** someone pushed that branch. Delete it.
- **A tag on another commit, or one that names another run or none** (a lightweight tag, or one made by hand):
  tags never move or get deleted. Raise the version on `main` and release that. If a lock waits on such a tag,
  finish that release by hand, then delete `release-in-progress`.
- **A bad version is out:** release a fixed one. The owner can `cargo yank` the bad one, which keeps new projects
  from picking it up.

A pull request that changes `release.yml` runs it as a dry run: it builds the seven binary archives and packages
the crates at the pull request, runs the consumers' tests, takes no lock, makes no tag and publishes nothing.

## Setting up a new tool

Once, by the owner:

1. On GitHub, protect `main` the same way as the other tools, and turn on "Automatically delete head branches"
   (Settings, General), so `release-bump` goes when its pull request merges.
2. Install the organization's GitHub App on the repository, with contents and pull requests read and write. Then,
   before these files are merged and before the first dispatch, add an environment called `app-broker` that only the
   branch `main` can use, with no reviewers and no custom protection rule: GitHub silently creates a missing one on
   the first run that names it, without any policy. Put the App's id and private key there as the secrets
   `GH_APP_ID` and `GH_APP_PRIVATE_KEY`. The release tags and opens the bump pull request with its token, because
   checks don't run on a pull request opened with the workflow's own token. Without them, a release fails in its
   first job, `app`, before it takes the lock.
3. Add a tag ruleset for `v*` that refuses moving or deleting a tag, and lets the App create one. The release
   makes annotated tags; don't tag a version by hand.
4. Add an environment called `crates-io` that only `main` can use.
5. Pin release-plan 0.4.5 or later in `ci/tools.txt`.
6. Optional: the repository variables `RELEASE_MAX_COMMITS` (10) and `RELEASE_MAX_HOURS` (24).
7. Merge the release files with version 0.1.0 and dispatch Release. It makes the GitHub release, and only warns
   about crates.io: trusted publishing can't create a crate.
8. Publish that commit by hand, with a crates.io token that can only publish new crates and expires in a day.
   Revoke it afterwards.
9. In each publishable crate's settings on crates.io, add a trusted publisher: repository `tinkworks/pgmem`,
   workflow `release.yml`, environment `crates-io`. Then turn on "Require trusted publishing for all new versions",
   so that a leaked token can't publish.
