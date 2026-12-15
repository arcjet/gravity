# Release

Pushing a `v*` tag runs the [Release workflow](.github/workflows/release.yml),
which publishes `arcjet-gravity` to crates.io and creates a GitHub Release.

## Prerequisites

The workflow authenticates to crates.io with
[Trusted Publishing][trusted-publishing], so the repository holds no crates.io
token. This one-time setup must be in place:

1. A `release` environment exists under the repository's Settings →
   Environments, with required reviewers and **Prevent self-review** on, and a
   deployment tag rule for `v*`. The publish job waits for a reviewer other
   than the person who pushed the tag to approve.
2. `arcjet-gravity` has a Trusted Publisher entry under its
   [crates.io settings](https://crates.io/crates/arcjet-gravity/settings):
   - Repository owner: `arcjet`
   - Repository name: `gravity`
   - Workflow filename: `release.yml`
   - Environment: `release`

   A user owner of the crate must add it. Membership of the
   `github:arcjet:rust-team` team owner is not enough.

3. The `Release tags` [tag ruleset](https://github.com/arcjet/gravity/rules)
   restricts creating, moving and deleting `v*` tags to members of the
   `arcjet/rust-team` GitHub team.

[trusted-publishing]: https://crates.io/docs/trusted-publishing

## Process

1. Set `version` in `cmd/gravity/Cargo.toml`, run `cargo build` so
   `Cargo.lock` matches, and change the version on the first line of
   `cmd/gravity/tests/cmd/help.stdout` and `version.stdout`. Land the change
   on `main`.
2. Tag that commit on `main` and push the tag. Only members of
   `arcjet/rust-team` can push it:

   ```sh
   git tag v0.1.0
   git push origin v0.1.0
   ```

3. The workflow runs these jobs:
   1. **Preflight** checks that the tag is `v` followed by a semver version,
      that it matches the crate's version, that `main` holds the tagged commit,
      and that crates.io does not already have the version. Its summary names
      the tag, commit and version.
   2. **Test** runs `ci.yml`, the same gate as pull requests.
   3. **Publish** waits for approval on the `release` environment, then
      publishes to crates.io. A reviewer other than the person who pushed the
      tag approves it under the run's **Review deployments** button.
   4. **Create GitHub Release** creates a release with generated notes.
4. Check the version on [crates.io](https://crates.io/crates/arcjet-gravity)
   and the [Releases page](https://github.com/arcjet/gravity/releases).

## Versioning

Gravity follows [Semantic Versioning](https://semver.org/). Under `0.x`, a minor
version bump can break compatibility. Under `0.0.x`, every version does.

## Troubleshooting

- **Preflight fails**: nothing was published. Fix the cause on `main`, delete
  the tag (`git push origin :refs/tags/v0.1.0`), and tag again. Only members
  of `arcjet/rust-team` can delete the tag.
- **Test fails**: nothing was published. Proceed as for a preflight failure.
- **Publish runs without asking for approval**: GitHub reads the `release`
  environment's protection rules when the job reaches it, so rules saved later
  do not apply to that run. Cancel the run, check the rules, and re-run the
  failed jobs.
- **Publish fails with an authentication error**: check that the Trusted
  Publisher entry matches the repository, workflow filename and environment
  name exactly. Then re-run the failed jobs; the tag can stay.
- **GitHub Release fails after publishing**: crates.io already has the
  version, so do not re-tag. Re-run the failed job, or run
  `gh release create v0.1.0 --verify-tag --generate-notes`.
