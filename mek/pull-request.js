// What mek (tinkworks/mek) checks on a pull request to tinkworks/pgmem, beside .github/workflows/ci.yml.
// Shadow only: mek posts these checks and nothing requires them; ci.yml's checks stay the required
// ones until mek can run the jobs that need a machine (tinkworks/mek#49, #50).
//
// mek runs this file as it is on the default branch, on the files as they would be after the merge.
// Only the functions that need no machine are here. They read the repository through GitHub's API:
// nothing builds and no script runs.
//
// `plan`'s paths are a copy of ci-verdict.toml's: change both (scripts/check-mek-plan.py compares them).
// A changed file that none of them covers runs every check.
const { rust } = await plan({
  nothing: [
    "*.md",
    ".claude/**",
    ".github/dependabot.yml",
    ".shellcheckrc",
    "LICENSE*",
    "Makefile",
    "_typos.toml",
    "bacon.toml",
    "parity/**",
  ],
  check: {
    rust: {
      paths: [
        ".cargo/**",
        ".config/**",
        ".github/workflows/*.yml",
        ".gitignore",
        "Cargo.lock",
        "Cargo.toml",
        "ci-verdict.toml",
        "ci/**",
        "clients/**",
        "clippy.toml",
        "conformance/**",
        "crates/**",
        "deny.toml",
        "examples/**",
        "fuzz/**",
        "mek/**",
        "repo-rules.toml",
        "rust-toolchain.toml",
        "rustfmt.toml",
        "scripts/**",
      ],
    },
  },
});

await Promise.all([
  // Compiles nothing.
  repoRules(),
  lockRules({ when: rust }),
]);
