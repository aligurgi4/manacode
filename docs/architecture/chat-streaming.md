# Streaming chat

Interactive `manacode-cli chat` displays assistant text incrementally as the
local Ollama model generates it. Streaming is carried end-to-end without
faking chunks from a completed response.

## Provider layer

`manacode-provider` exposes a provider-neutral streaming interface:

- `ProviderCapabilities::streaming` advertises support (`true` for
  `OllamaProvider`; defaults to `false` and fails closed).
- `Provider::chat_stream(messages, tools) -> Result<Box<dyn ProviderStream>>`
  starts a stream. Providers that do not implement it return
  `ProviderError::UnsupportedCapability("chat streaming")`.
- `ProviderStream::next_event()` yields `ChatStreamEvent::Delta(String)` or
  `ChatStreamEvent::ToolCalls(Vec<ToolCall>)` as chunks arrive.
- `ProviderStream::response()` returns the complete `ChatResponse` only after
  the stream completed; it fails with `ProviderError::InvalidResponse`
  otherwise.

`OllamaProvider` sends `stream: true` to `/api/chat` and parses NDJSON
incrementally from the HTTP response body. It:

- enforces the same 16 MiB raw-body limit cumulatively across the stream (plus
  declared `Content-Length` rejection before reading);
- validates every line, assistant role, tool-call structure/count/arguments,
  and emits tool-call events only when tools were provided;
- requires a final line with `done: true`; EOF before completion, malformed
  JSON, wrong roles, or oversized bodies fail closed with
  `ProviderError::InvalidResponse`;
- maps transport timeouts to `ProviderError::Timeout` and propagates HTTP
  status/request failures through existing provider errors.

The non-streaming `chat`/`chat_with_tools` API and `ollama.chat` IPC method are
unchanged.

## IPC protocol

Streaming uses a separate JSON-RPC method so existing single-response clients
and multiplexed connections remain compatible:

```text
--> {"jsonrpc":"2.0","id":7,"method":"ollama.chat.stream",
     "params":{"messages":[...],"tools":[...]}}
<-- {"jsonrpc":"2.0","method":"ollama.chat.delta",
     "params":{"request_id":7,"content":"Hel"}}
<-- {"jsonrpc":"2.0","method":"ollama.chat.tool_calls",
     "params":{"request_id":7,"tool_calls":[...]}}
<-- {"jsonrpc":"2.0","id":7,"result":{"done":true}}
```

- Notifications are ordered, carry the originating `request_id`, and are
  followed by exactly one standard JSON-RPC response: `{"done":true}` on clean
  completion or an error object on failure.
- `ollama.chat.delta` carries non-empty incremental assistant text.
- `ollama.chat.tool_calls` carries validated tool calls requested by the model;
  interactive chat streaming does not execute them. Model tool execution uses
  the separate Phase 4 `agent.run` method, its own `agent.event` stream, and
  the permission/approval/audit path; see
  [`phase-4-agent-runtime.md`](phase-4-agent-runtime.md).
- Invalid params, invalid messages/tools, and local-only tool names are
  rejected before calling the provider. Malformed stream notifications are
  rejected by `manacode_ipc::parse_chat_stream_notification`.

## Daemon behavior and limits

`manacoded` treats `ollama.chat.stream` like other chat work:

- request admission, the per-client and daemon slots, and the request timeout
  cover the entire stream lifetime;
- the chat worker gate (`active_streams`) is held until the stream terminates;
- each notification is queued through the connection's bounded outbound queue,
  preserving backpressure and ordering with other requests;
- `max_response_bytes` is enforced cumulatively across all stream frames,
  reserving space for the terminal error/done frame. Overflow stops reading the
  provider stream and returns `-32099` ("Response exceeded configured size
  limit") without writing past the configured cap;
- provider errors and timeouts terminate the stream with the standard provider
  error code (`-32004` for incomplete/malformed responses, `-32002` for
  provider timeout, `-32098` for daemon request timeout, etc.);
- client disconnect, client write failure, and request timeout abort the
  stream task, dropping the provider stream and closing the Ollama HTTP
  request/connection.

## CLI and TUI behavior

`manacode-cli chat` uses a dedicated Unix socket connection for each streaming
chat turn and reads newline-delimited frames incrementally:

- every delta is applied to the currently streaming assistant message
  immediately as it arrives;
- the cumulative raw response size is capped at 1 MiB and the whole turn is
  bounded by the existing chat response timeout;
- frames must match `request_id`, follow the expected notification shape, and
  end with `{"done":true}` or a valid JSON-RPC error;
- partial text already received remains visible if the stream errors, is
  incomplete, times out, or is cancelled, but failed/cancelled turns are not
  committed to conversation history;
- `Esc` or `Ctrl+C` during an active response cancels it by shutting down the
  dedicated stream socket; the daemon observes the disconnect and aborts the
  provider stream. Cancellation is reported as `Chat cancelled`.

### TUI scrolling, selection, and clipboard

The interactive TUI wraps conversation lines itself into visual rows so scroll
and selection positions match what is actually on screen:

- the view follows new output only while it is already at the bottom; scrolling
  up with `PageUp`/`PageDown`, the mouse wheel, or `Up`/`Down` (when the input
  is empty) pins the top visual row so streaming deltas do not move the
  viewport; scrolling back to the bottom re-enables tail following, and
  submitting a new message returns to the tail;
- terminal resize re-wraps rows, clamps the scroll offset, preserves tail
  following, and clears any active selection;
- mouse capture is enabled only while the TUI is active and disabled on exit;
  left-button dragging over the conversation highlights the selection
  (including across wrapped rows and scrolled history), and release copies the
  selected text with an OSC 52 sequence interpreted by the terminal emulator;
  wrapped fragments of one source line are copied without artificial newlines;
- selection is display-only and never modifies conversation history; `/clear`
  resets scroll, selection, and follow state.

## Tests

- Provider tests cover gated early delta delivery, multi-chunk content,
  tool-call events, incomplete/malformed streams, declared/chunked oversize
  responses, and plain-chat validation.
- IPC tests cover request validation, notification wire shape, and strict
  notification parsing.
- Daemon smoke tests cover delta forwarding before model completion, tool-call
  forwarding, partial output followed by provider error, cumulative size
  limits, disconnect cancellation closing the provider connection, and request
  timeout cancellation.
- CLI/TUI unit tests cover callback delivery before the final frame is sent,
  split frames/multiple chunks/tool-call events, partial output on error,
  incomplete/mismatched streams, cumulative size limit, timeout, socket
  cancellation, incremental rendering, history commit rules, and Esc/Ctrl+C
  cancellation. TUI render tests use `ratatui`'s `TestBackend` to verify
  wrapped-row paging and mouse-wheel scrolling, tail-follow versus pinned
  streaming scroll, resize clamping/reflow, selection highlighting and text
  extraction across wrapped and scrolled rows, and OSC 52 base64 encoding.

## Remaining limitations

- Tool calls are streamed and validated as events but are not executed by
  interactive chat (`ollama.chat.stream`); tool execution is available only
  through `agent.run` and the TUI `/agent` command.
- Streaming `ollama.chat.stream` is used by interactive chat; the one-shot
  `manacode-cli ollama chat` command intentionally keeps using non-streaming
  `ollama.chat` and pretty-prints the final JSON result.
- CLI/TUI cumulative response size is fixed at 1 MiB (matching the existing
  client response bound) even if the daemon allows a larger configured limit.
- Automation exercises the real CLI/TUI stream reader and TUI state
  transitions separately from the daemon smoke tests; there is no PTY-driven
  full-screen TUI integration test.
