# SPT Remote Client Connectivity

Investigation into why SPT game clients fail to connect to a remote dedicated server through Quartermaster's proxy.

## Root Cause: Hardcoded Backend URLs

SPT 4.x can advertise its local or upstream-facing URL rather than the origin a remote player can reach. The proxy rewrites URLs on these routes:

| Endpoint | Fields | Purpose |
|---|---|---|
| `/launcher/server/connect` | `backendUrl` | Primary backend URL sent to launcher/game |
| `/client/game/mode` | `backendUrl` | Game endpoint used for the next startup requests |
| `/client/game/config` | `backend.{Lobby,Trading,Messaging,Main,RagFair}` | Per-subsystem API URLs |
| `/client/notifier/channel/create` | `ws`, `notifierServer`, `server` | WebSocket notifier connection |

The SPT Docker container's entrypoint (`LISTEN_ALL_NETWORKS=true`) also force-resets `backendIp` to `0.0.0.0` on every boot, overwriting any manual config changes.

## The SPT Launcher URL Pass-Through

The SPT launcher reads the server URL from `SPT/user/launcher/config.json` and passes it to the game process. Stock SPT always passes `https://127.0.0.1:6969` regardless of the config — the **Fika Installer** patches `Assembly-CSharp.dll` (via SPT's delta patches in `SPT_Data/Launcher/Patches/`) to make the game use the launcher config URL instead.

On Linux, the Fika Installer CLI (`wine Fika-Installer.exe install fika`) crashes during shortcut generation (COM interop) but successfully applies the delta patches before that. The Fika client plugin must be installed manually afterward.

## Current Notifier Proxy Evidence

Historical SPT 4.0-era deployments reported notifier failures behind L7 reverse proxies, but that is not a universal limitation of the current stack. On December 2, 2026, the Mars deployment running SPT 4.1.6, Fika Server 2.4.2 and Quartermaster 0.6.0 passed a 90-second connection to the actual SPT notifier through Caddy and public WSS443. A separate authorized text-mail test delivered an SPT `new_message` application frame through the same public route in 36 ms.

The measured configuration defect was the advertised destination: `/client/notifier/channel/create` returned the public hostname with `:6969`, while the reachable notifier used public443. A successful public101 alone is insufficient evidence of upstream registration or application delivery; control pongs may also be proxy-local.

These results do not establish compatibility with every client/version, frame pattern, or Fika's separate `/fika/notification/` socket. Actual in-game gift delivery with claimable attachments, reconnect recovery and managed-headless behavior remain rollout acceptance checks, not conclusions from the text-mail probe.

## Public443 Notifier Routing

Quartermaster selects response-rewrite targets by exact route membership:

- **`proxy_rewrite_http_paths`**: Rewrite to the hostname in `proxy_rewrite_http_host`, falling back to `external_url`, without a port. HTTPS/WSS therefore use public443. This preserves proxy features such as raid tracking and metrics.
- **`proxy_rewrite_direct_paths`**: Rewrite to the `external_url` hostname with `proxy_rewrite_target_port` or the SPT server port (normally 6969). This remains an optional legacy deployment choice, not a prerequisite for notifier operation.

For a deployment where all external notifications must use public443, move `/client/notifier/channel/create` into the HTTP list and remove it from the direct list. For example:

```toml
external_url = "https://tarkov.example.com"
proxy_rewrite_http_host = "tarkov.example.com"
proxy_rewrite_http_paths = [
  "/launcher/server/connect",
  "/client/game/mode",
  "/client/game/config",
  "/client/notifier/channel/create",
]
proxy_rewrite_direct_paths = []
```

Preserve any unrelated route entries and keep the notifier path in exactly one list. The defaults still classify notifier creation as direct; this example is an explicit deployment configuration, not a global default change. Keep the internal SPT listener/backend port at 6969, and retain trusted public TLS and existing authentication settings. No new binary or speculative Caddy, DNS or firewall change is required for this path-list correction.

Managed headless clients receive loopback addresses rather than public DNS. Moving notifier creation to the HTTP list changes their notifier authority from `127.0.0.1:<server_port>` to `127.0.0.1:<web_port>` (normally `127.0.0.1:9190`), which must be validated through the local proxy. Preserve the trusted-local identity and forwarded-header protections. This routing distinction also applies with `proxy_auth = false`; that setting does not alter Quartermaster dashboard or API access.

Response rewriting supports both zlib-compressed and plain JSON metadata. Verify `server`, `notifierServer` and `ws`, along with unchanged channel IDs and paths, in both formats. Existing clients may retain the old destination until their notification channel is recreated.

A disk edit alone does not refresh Quartermaster's in-memory configuration. Back up the configuration securely, establish a no-player/no-raid maintenance window, verify headless display isolation and lifecycle policy, and load the change through a controlled service restart or an existing authenticated configuration-persistence path. Verify SPT/headless identities and start times are unchanged. Roll back the exact configuration if health or acceptance fails.

## Optional Legacy Direct Routing

Deployments that independently require split routing can retain notifier creation in the direct list, with the HTTP endpoints in the HTTP list. If the services have different hostnames, use `proxy_rewrite_http_host` for the player-facing HTTPS hostname and `external_url` for the direct hostname.

A legacy TCP passthrough on port 6969 can be handled via iptables DNAT on the reverse proxy machine:

```bash
sudo iptables -t nat -A PREROUTING -p tcp --dport 6969 -j DNAT --to-destination <server_ip>:6969
sudo iptables -t nat -A POSTROUTING -p tcp -d <server_ip> --dport 6969 -j MASQUERADE
sudo ufw route allow proto tcp to <server_ip> port 6969
```

Direct routing is not a fallback for a deployment that requires external traffic on public443. It requires its own reachability and certificate configuration; do not disable TLS verification or authentication to make it work.

## Alternative: Full Direct Connection

If deployment policy permits direct access and L7 proxy features are not needed, clients can connect directly to SPT on port 6969 (e.g., `https://hostname:6969` in the launcher config). This bypasses Quartermaster's HTTP/WebSocket proxy and loses its proxy-based features. It is an optional topology, not a requirement established by the current notifier tests.

## Client Setup Requirements

For a remote Fika server on Linux:

1. Install SPT client (via SPT installer or spt-additions script)
2. Run the Fika Installer CLI to patch `Assembly-CSharp.dll`: `wine Fika-Installer.exe install fika`
3. Install the Fika client plugin (`BepInEx/plugins/Fika/Fika.Core.dll`) manually
4. Set the server URL in `SPT/user/launcher/config.json`
5. Sync client-side mods from the server (all server mods with client components must be present)

## Gotchas

- The Fika Installer's `uninstall` command removes the Fika client plugin but does NOT revert the `Assembly-CSharp.dll` patch. A fresh `install fika` will re-apply patches but crash on shortcut generation (Wine COM issue) before downloading plugins.
- `DynamicMaps` requires `Unity.VectorGraphics.dll` in `EscapeFromTarkov_Data/Managed/` — missing this causes a hard crash at startup with a `ReflectionTypeLoadException`.
- Server-side mods that add custom item templates (e.g., WTT-PackNStrap's `CustomContainerTemplate`) will cause client errors if the corresponding client mod isn't installed or can't load due to missing dependencies.
- NarcoNet (client-side modsync) expects NarcoNet server endpoints (`/narconet/version`), which don't exist when Quartermaster provides modsync instead.
