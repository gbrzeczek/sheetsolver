# Deploying to the server

Every push to `main` (or Actions → Deploy → Run workflow) builds the
image, pushes it as `ghcr.io/gbrzeczek/sheetsolver:<commit>`, and deploys
it to the home server. `.github/workflows/deploy.yml` only calls the
shared workflows in
[gbrzeczek/homelab-actions](https://github.com/gbrzeczek/homelab-actions),
whose README has the details:

1. The runner joins the tailnet as `tag:ci` through Tailscale workload
   identity federation: GitHub's OIDC token is the credential, so the
   repository holds no Tailscale or SSH secret.
2. It ships `deploy/` (with a generated `.env` holding `IMAGE_TAG`) over
   Tailscale SSH to `/opt/apps/sheetsolver/current/`, keeping the deploy
   before it in `previous/`.
3. It runs `docker compose up -d --wait` as project `sheetsolver` and
   rolls back to `previous/` if the container does not come up.

The app has no secrets. If it gets some, put them in the repository's
`production` environment; they end up in `.env` on the server.

## Cloudflare

The domain is served through Cloudflare (free plan). The server limits
each visitor to 2 jobs at a time, and reads who the visitor is from the
`CF-Connecting-IP` header Cloudflare sets (`SHEETSOLVER_CLIENT_IP_HEADER`
in `deploy/docker-compose.yml`; `docs/API.md`, *Limits*). Two settings
make that hold:

### Reachable only through Cloudflare

Anyone who finds the server's address could otherwise skip Cloudflare,
and send any `CF-Connecting-IP` to escape the limit. Either:

- **A Cloudflare Tunnel** (recommended, free): `cloudflared` on the
  server connects out to Cloudflare, so no port needs to be open to the
  internet. In the Cloudflare dashboard, Zero Trust → Networks →
  Tunnels → create a tunnel of type *Cloudflared*, and copy its token.
  Run it next to the app, on the `web` network:

  ```yaml
  # in the reverse proxy's compose file, or a compose file of its own
  services:
    cloudflared:
      image: cloudflare/cloudflared:latest
      command: tunnel --no-autoupdate run
      environment:
        TUNNEL_TOKEN: "<the tunnel's token>"
      restart: unless-stopped
      networks: [web]
  networks:
    web:
      external: true
  ```

  In the tunnel's *Public hostnames*, route the domain to the reverse
  proxy (or straight to `http://sheetsolver:8080`; Cloudflare then
  handles TLS). Then remove the domain's old `A`/`AAAA` records pointing
  at the server (the tunnel adds its own `CNAME`), and close ports 80
  and 443 in the server's firewall.
- **Or a firewall** that lets in ports 80 and 443 only from Cloudflare's
  addresses (<https://www.cloudflare.com/ips/>), kept up to date. Mind
  that Docker's published ports skip `ufw`'s rules; filter in the
  `DOCKER-USER` chain or at the host provider's firewall.

Check: `curl -sk https://<server's public IP>/openapi.json -H 'Host:
<domain>'` must fail.

### A rate-limiting rule

The free plan allows one rule, over 10 seconds. It turns away floods
before they reach the server; the server's own limit is what keeps one
visitor from taking every solver. Security → WAF → *Rate limiting
rules* → create:

- When incoming requests match: *URI Path* equals `/jobs` **and**
  *Request Method* equals `POST`.
- With the same characteristics: *IP*.
- When rate exceeds: 10 requests per 10 seconds.
- Then: *Block*, for 10 seconds.

A woodworker sends one job at a time, so this never touches them.

Leave the rest at Cloudflare's defaults: its DDoS protection is always
on. *Bot Fight Mode* is not needed and can block scripts that use the
API. Event streams (`GET /jobs/{id}/events`) pass through: Cloudflare
closes a connection idle for 100 s, and the server sends a keep-alive
every 15 s.

## By hand

On the server:

```bash
docker compose -p sheetsolver ps
docker compose -p sheetsolver logs -f sheetsolver
```

Rolling back by hand: see the homelab-actions README, *On the server*.

## Logs, traces and metrics

The server sends them to the OpenTelemetry Collector at
`OTEL_EXPORTER_OTLP_ENDPOINT` (`deploy/docker-compose.yml`), and they show up
at `monitor.gbrzeczek.dev`. Without that variable nothing is sent. Logs go to
stderr either way.

A trace holds the route, the status, the visitor's address (IPv6 only as its
/64) and the browser, and how a job ended. It never holds a job's id, which
is all it takes to read the job, nor its name or parts.
