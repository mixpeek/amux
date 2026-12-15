# Capability discovery: MCP, OpenAPI and Converse

Owner, 2026-12-15: make Converse understand everything amux can do, using MCP
or OpenAPI, whichever is best practice, and label how each tool travels.

## Decision

Both, for different callers, generated from one source.

- **MCP is how an agent uses amux.** `POST /api/mcp-server` (JSON-RPC 2.0 over
  HTTP) offers seven tools: `discover`, `search`, `call`, `troubleshoot`,
  `session`, `ask`, `events`. Three of them do progressive discovery: find the
  family, read its docs, then call the route. amux has several hundred routes,
  and a model that reads its tool list on every turn (a voice model above all)
  should see a handful of tools, never one per route. Each MCP tool carries
  annotations (`readOnlyHint`, `destructiveHint`, `openWorldHint`).
- **OpenAPI 3.1 is the contract for code.** `GET /api/openapi.json` lists every
  mounted route and method, tagged by family with the family's own summary,
  path parameters declared, auth schemes named, and a pointer to the MCP
  server (`x-amux-mcp`). Importers, codegen and frameworks that expect OpenAPI
  read it. Bodies are mostly untyped JSON in the handlers, so the document does
  not invent schemas; each operation points at its family docs.
- **One source.** `/api/discover`, the MCP server and the OpenAPI document are
  all built from `request_log::ROUTE_TABLE` and the modules' own doc comments,
  so none can name a route the server does not mount.

## Converse

A Realtime voice session gets six worker tools (`ask_worker`, `ask_chat`,
`worker_status`, `tell_worker`, `read_terminal`, `worker_board`) plus every
MCP tool as `amux_<name>`, generated from the MCP list.

- **Effect in the words the model reads.** A Realtime function has no
  annotations field, so each `amux_` description now starts with its effect
  from the MCP annotations: "Read only.", "Writes; confirm first.", or "May
  write or delete (a GET only reads); confirm first." The session instructions
  hold the confirmation policy.
- **One path for every call.** The model emits a function call; the client
  (browser over WebRTC, iOS app over WebSocket) forwards it to
  `POST /api/converse/{worker}/tool`; amux runs it and returns the result.
  `amux_` tools run on loopback as the worker with a run token, so every gate
  and refusal applies.
- **Not the Realtime API's remote-MCP tool.** It would have the model
  provider's servers call this amux directly, which needs a public endpoint and
  a credential held outside amux. The bridge keeps both on this machine.
- **The manifest.** `GET /api/converse/tools` lists every voice tool with its
  effect, who it runs as and the path it takes, built from the same list the
  session gets.

## Checks

- `discover::tests::the_openapi_document_covers_every_mounted_route`
- `converse_tools::tests::every_amux_tool_states_its_effect_and_every_voice_tool_is_in_the_manifest`
