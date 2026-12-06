> **Archived.** `kumikit.threads` now lives in the main repository,
> [`kumikit/kumikit` → `plugins/threads`](https://github.com/kumikit/kumikit/tree/main/plugins/threads),
> and ships preinstalled with Kumikit since `v0.1.0-m8.1`. This repository is no longer
> updated; open issues and pull requests in [kumikit/kumikit](https://github.com/kumikit/kumikit).

# kumikit-plugin-threads

First-party Kumikit core plugin (`kumikit.threads`) providing agent tools for thread
coordination over Kumikit's MCP tool gateway:

- `wake_me` — schedule a deferred message to wake the calling thread at a time, after
  another thread's turn ends, after a command exits, or when a polled command succeeds.
- `list_threads` — list threads in the calling thread's workspace.
- `read_thread` — read a bounded, paged slice of another thread's events.
- `list_queue` — inspect queued and deferred messages on a thread.
- `suggest_title` — suggest a concise title for a thread (never overrides a user rename).
- `message_thread` — send a message to another thread (requires approval).
- `queue_message` — queue or defer a message on a thread (requires approval).
- `steer_thread` — steer a running thread mid-turn or queue if idle (requires approval).
- `cancel_deferred` — cancel a queued or deferred entry (requires approval).

Built solely on the public `kumikit-tool` SDK (`kumikit:tool/plugin@0.1.0`).
