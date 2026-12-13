# Getting Started with the Conductor API Server

This guide covers running `conductor-web`, the API server behind the [iPhone app](https://github.com/devinrosen/conductor-mobile-ios). It serves the `/api` routes and live events (`/api/events`), and runs background jobs such as gate and feedback alerts. It has no web pages: any path outside its routes returns a 404.

## Prerequisites

- Everything listed in [Getting Started with the CLI](getting-started-cli.md)

## Build & Run

```bash
# From a checkout
cargo run --bin conductor-web

# Or install it into ~/.cargo/bin and run it from anywhere
./install-web.sh
conductor-web
```

The server starts at **http://localhost:3000**. Check it with `curl http://localhost:3000/health`. The API reference is at http://localhost:3000/api/docs, and the OpenAPI document at `/api/openapi.json`.

## Custom Bind Address

By default, the server binds to `127.0.0.1:3000` (localhost only). You can override the host and port with environment variables:

| Variable | Default | Description |
|---|---|---|
| `CONDUCTOR_HOST` | `127.0.0.1` | IP address to bind to |
| `CONDUCTOR_PORT` | `3000` | Port to listen on |

To allow access from other devices on your network (e.g. over Tailscale):

```bash
CONDUCTOR_HOST=0.0.0.0 cargo run --bin conductor-web
```

To change the port:

```bash
CONDUCTOR_PORT=8080 cargo run --bin conductor-web
```

## Remote Access via Tailscale

If you want to reach the server from your phone or another device on your [Tailscale](https://tailscale.com/) network, use `tailscale serve` to proxy traffic to the local server:

```bash
tailscale serve --bg 3000
```

This forwards your Tailscale hostname to `localhost:3000` with automatic HTTPS.

> **macOS note:** The Tailscale CLI isn't on your PATH by default. Either use the full path or create an alias:
> ```bash
> # Full path
> /Applications/Tailscale.app/Contents/MacOS/Tailscale serve --bg 3000
>
> # Or add an alias to ~/.zshrc
> alias tailscale="/Applications/Tailscale.app/Contents/MacOS/Tailscale"
> ```

To stop serving:

```bash
tailscale serve --bg 3000 off
```
