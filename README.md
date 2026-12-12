# feno-mcp-gitlab

GitLab.com and self-managed GitLab MCP adapter using the GitLab REST v4 API.
Set `GITLAB_TOKEN` and optionally `GITLAB_URL` (default `https://gitlab.com`),
then run `feno-mcp-gitlab` over stdio. A GitLab installation under a URL
prefix is supported. `--tools-json` prints the portable schema array without
credentials or network access. Tokens are sent only to the configured origin;
redirects are disabled. Use TLS for remote installations.

The portable tools are `get_issue`, `search_issues`, `get_pr`, `get_pr_diff`,
`get_ci_logs`, `post_comment`, `create_or_update_pr`, and `submit_pr_review`.
Repository names are full `namespace/project` slugs. Issue and merge-request
IIDs can collide on GitLab: `post_comment` chooses the issue when both exist.
Use a scoped token and an external approval gate for mutation tools.
`submit_pr_review` checks the full MR head and diff SHA first, maps added and
context lines to GitLab diff positions (including renamed paths), and posts
each thread separately. `APPROVE` calls GitLab's SHA-gated approval endpoint
last. `REQUEST_CHANGES` posts a clearly marked review comment, then attempts
GitLab's GraphQL `mergeRequestRequestChanges` mutation; it generally requires
the token user to be an assigned reviewer. If that API is unavailable, the
result is `changes_requested_unavailable`: the comment is the fallback, **not**
a formal change-request state. Permission and reviewer errors are reported as
errors rather than treated as an unsupported API.

Reviews are **not atomic**: a failure reports completed discussion IDs and
the failed step; a network failure can leave the last step's outcome unknown.
Inspect GitLab before retrying to avoid duplicate comments. GitLab has no SHA
precondition for discussions or request-changes; head validation and rechecks
cannot eliminate races with pushes. Inline positions refer to the specified
diff version, and approval alone is server-side SHA-gated. Inline comments
target new-side added or context lines, not deleted-only lines. Suggestion
blocks can be supplied in the comment body using GitLab's Markdown syntax.

Diffs omit Cargo and npm lockfiles unless requested with `path_glob`; traces
are bounded, cleaned of terminal escape sequences and GitLab section markers.
Events advertise `issue.updated`, `merge_request.updated` and
`pipeline.completed`. Pipeline filters include `sha`, `ref` and `status`.
Cursor authentication is derived from the token; rotating it invalidates
existing cursors.

## Development status

Run `cargo test --locked` to exercise the adapter with mocked GitLab endpoints.
No GitLab credentials or production repositories are required for these tests.
Polling currently handles conditional requests and rate-limit delays, but
large result sets and timestamp ties require further pagination testing before
production use.

## Container or native binary

Build locally with rootless Podman (or replace `podman` with `docker`). The first command after the build checks the schema without any credentials.

```sh
podman build -t localhost/feno-mcp-gitlab:local .
podman run --rm --network=none localhost/feno-mcp-gitlab:local --tools-json
# Export the variables described above before launching the connector.
podman run --rm -i --read-only --cap-drop=ALL --security-opt=no-new-privileges \
  --env GITLAB_TOKEN \
  localhost/feno-mcp-gitlab:local
```

Use `-i` without a TTY: MCP JSON-RPC uses stdin and stdout. The image runs as UID 65532. Pass secrets by environment variable name at runtime, never as build arguments.

For a release with a published image, `feno plugin install gitlab --method container` and `feno plugin enable gitlab --agent <agent-id> --method container` select the catalog's pinned GHCR image. Use `--method binary` for a native archive. Both modes expose the same tools and require the same host policy. See the [catalog guide](https://github.com/fenocroft/feno-plugins#native-and-container-delivery).
