---
title: "Add more MCP servers"
description: Give an agent more tools and pages from other MCP servers, yours or someone else's, with a name and a URL.
---

Your [agent core](../agent-core/) doesn't have to carry every tool itself. If the agent needs a partner's API, a shared internal service or some public MCP server, the agent core lists it in its settings and newt connects to it too.

```json title="the agent core's newt extension"
{
  "model": "default",
  "servers": [
    { "name": "crm", "url": "https://crm.example.com/mcp", "auth_env": "CRM_TOKEN" },
    { "name": "sourcing", "url": "stdio:node ./sourcing/server.js" }
  ]
}
```

Each server gets a `name`, a `url` (http, https or `stdio:`, same as the agent core) and optionally `auth_env`, the environment variable newt sends as its bearer token. [Protocol 2.1](../protocol/#21-extra-servers) has the exact rules for each field.

## Pick the tools you need

By default the agent gets every tool the server lists. Some servers list a hundred, and each one costs you tokens and makes it harder for the model to pick the right one. Some can also do things you'd rather not let an agent do. So name the ones you want:

```json
{
  "name": "github",
  "url": "https://api.githubcopilot.com/mcp/",
  "auth_env": "GITHUB_TOKEN",
  "tools": ["list_issues", "create_issue"]
}
```

Use the names the server gives them. The model never hears about the others and can't call them.

## Ask before a tool runs

Some tools you want the agent to have, but not to use on its own. Name those in `approve`:

```json
{
  "name": "github",
  "url": "https://api.githubcopilot.com/mcp/",
  "auth_env": "GITHUB_TOKEN",
  "tools": ["list_issues", "create_issue"],
  "approve": ["create_issue"]
}
```

When the agent calls `create_issue`, newt doesn't run it. Your app gets this on the [live feed](../events/#show-progress-in-your-app) instead:

```json
{ "type": "approval_needed", "name": "github__create_issue", "input": { "title": "Login is broken" }, "approval": "9f2c…" }
```

Show the person what's about to happen, with a yes and a no. On a yes, send the id back with an event:

```sh
curl localhost:7878/v1/agents/assistant/sessions/ana/events \
  -H "Authorization: Bearer $TOKEN" \
  -d '{ "id": "yes-1", "text": "Approved.", "policy": "queue", "meta": { "newt/approved": ["9f2c…"] } }'
```

The agent makes the call again and this time it runs, once. If it changes even one argument, newt asks again. On a no, send an event that says no.

The model can't approve anything itself, because it never sees `meta`. But anyone who can set `meta` can, so fill it in on your server and don't take it from the browser. In `newt chat` you just type `/approve`.

For your own tools you don't need this. They can [ask first](../tools/#slow-tools-asking-first-and-long-jobs) themselves, and word the question better. [Protocol 2.6](../protocol/#26-calls-that-wait-for-approval) has the exact rules.

## How their tools and pages are named

An extra server's tools, pages and skills always live under its name:

| The server has | The model sees |
|---|---|
| Tool `search_jobs` | `crm__search_jobs` |
| Resource `jobs/acme-sre.md` | Page `crm/jobs/acme-sre.md` |
| Skill `refunds` | Skill `crm/refunds` |

The agent core's own tools and pages stay at the root. We prefix even when there's only one extra server, because tool names and paths get written into history. If adding a second server later renamed the first one's tools, every old turn would point at names that don't exist anymore.

## Which servers see the customer's data

Most MCP servers out there know nothing about newt, and they work fine. newt calls their tools, reads their resources, and treats every tool as `durable`.

Your own servers can opt in by declaring the `newt` extension, with an empty object:

```json title="server/discover result"
{ "capabilities": { "tools": {}, "resources": {}, "extensions": { "newt": {} } } }
```

Once they do, they get the session key and state with every call, and newt listens to what they say back about retention, pages and state. A plain server gets the tool call, an idempotency key and trace context, and that's it. So a server you don't run never sees which customer it's working for, and can't touch the session's pages or state. [Write tools](../tools/) covers what a server with the extension can do with it.

:::caution
Adding a server means trusting it. Its tool descriptions go into the model's prompt and its results go to the model, and newt doesn't check either. Only pick the tools you need.
:::

## When a server is down

One broken server shouldn't take the whole agent down with it. If newt can't reach a server, or the server offers a tool newt can't load, newt leaves it out of the turn and tells the model it's unavailable, so the agent can say so instead of guessing. Everything else runs as normal.

newt tries a server that was unreachable again every 30 seconds, and adds it back before the next turn once it connects. A server that was left out because of a bad tool waits until the agent core reconnects, since retrying won't change its tool list.
