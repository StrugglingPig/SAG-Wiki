# Team knowledge base

A SAG Wiki deployment can act as a cloud-hosted knowledge base for several agents. An
administrator creates teams in the administration page at `/admin`; every team owns a
working directory and a set of scoped keys. Agents use their own key over MCP.

This Skill never creates teams or keys. The administration page is the only place where
they are created, and the CLI is read-only for them.

## Identify the deployment

```bash
sag team list --json
sag team keys <team-id> --json
sag team admin-password status
```

`sag team list` reports the team ID, name, working directory and status. `sag team keys`
reports the key prefix and the read, write and delete grants without exposing the secret.
If the deployment has no team, say so and stop: teams are provisioned by an administrator
in `/admin`, and the administrator also creates the key that this agent should use.

## MCP tools a team key adds

A team key adds tools on top of `search` and `folders`:

| Tool | Grant | Purpose |
| --- | --- | --- |
| `list_documents` | read | List documents as paths relative to the team root |
| `ingest_status` | read | Read the status of an ingestion job |
| `write_document` | write | Create or replace one document |
| `ingest_link` | write | Fetch a public URL, convert it and index it |
| `delete_document` | delete | Delete one document |

Call `list_documents` first when you need to know what already exists.

## Write documents

Use `write_document` with a relative path inside the team working directory. The path is
the document identity, so updating a document means writing the same path again; never
invent a new file name such as `report-2026-12-01.md` to express an update.

```json
{
  "name": "write_document",
  "arguments": {
    "path": "projects/agent-a/report.md",
    "content": "# Report\n\n..."
  }
}
```

Use `content_base64` instead of `content` for binary documents; MCP accepts up to 4 MiB
per call. Use `if_match` with the revision returned by a previous write to update only
when the document is unchanged, and `if_none_match: true` when the document must not
exist yet.

Every write returns a job ID. Poll `ingest_status` with that ID until it reports `ready`
before searching for the new content. `unchanged` means the content was identical and the
index was left alone; `failed` means the write or the index step did not complete.

## Fetch links

```json
{
  "name": "ingest_link",
  "arguments": {
    "path": "ai/rag/reference.md",
    "url": "https://example.com/docs/architecture"
  }
}
```

Only public `http` and `https` addresses work; private and loopback addresses are
rejected. The path is reused on refresh, so a refresh replaces the same document.

## Delete documents

Use `delete_document` with the relative path. The document disappears from search results
after the job reports `ready`. Confirm with the user before deleting anything that was
not written during the current task.

## Boundaries

- A team key only reaches its own team. Never attempt a path from another team.
- Paths are relative. Absolute paths, `..`, drive letters and symbolic links are rejected.
- Files larger than 4 MiB go through HTTP `PUT /v1/files` with the same team key.
