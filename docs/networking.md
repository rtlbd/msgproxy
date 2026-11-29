# Private networking between msgproxy and its nodes

msgproxy calls every wa-gateway node's API with a key that can send from every number on it, and
every node calls msgproxy's webhook receiver. Neither direction belongs on the public internet.
This guide puts both on a WireGuard network: one private address per machine, encrypted between
machines, nothing exposed.

```
                 internet (clients)                       10.77.0.0/24 (WireGuard, UDP 51820)
                        │
                 ┌──────▼──────┐  wg0 10.77.0.1    ┌────────────────────────────┐
                 │  msgproxy   │◀─────────────────▶│ node-1  wg0 10.77.0.11     │
                 │  :8080      │                   │ wa-gateway :2785 (wg only) │
                 │ (TLS proxy  │◀─────────────────▶├────────────────────────────┤
                 │  in front)  │                   │ node-2  wg0 10.77.0.12     │
                 └─────────────┘                   └────────────────────────────┘
```

Only two things listen publicly: the TLS proxy in front of msgproxy's API (for clients) and
WireGuard's UDP port. The gateway's API and msgproxy's webhook receiver are reachable on the
WireGuard addresses only.

## 1. Keys

On every machine (msgproxy and each node):

```bash
sudo apt-get install -y wireguard
umask 077
wg genkey | sudo tee /etc/wireguard/private.key | wg pubkey | sudo tee /etc/wireguard/public.key
```

A private key never leaves its machine. Collect the public keys.

## 2. msgproxy host: `/etc/wireguard/wg0.conf`

```ini
[Interface]
Address    = 10.77.0.1/24
ListenPort = 51820
PrivateKey = <msgproxy private key>

[Peer]                               # node-1
PublicKey  = <node-1 public key>
AllowedIPs = 10.77.0.11/32

[Peer]                               # node-2
PublicKey  = <node-2 public key>
AllowedIPs = 10.77.0.12/32
```

`AllowedIPs` is one address per peer: a node can reach msgproxy, and only as itself. It cannot
claim another node's address, and nodes cannot reach each other through msgproxy unless
forwarding is switched on (leave it off).

## 3. Each node: `/etc/wireguard/wg0.conf`

```ini
[Interface]
Address    = 10.77.0.11/24            # .12 on node-2, and so on
PrivateKey = <this node's private key>

[Peer]                                # msgproxy
PublicKey           = <msgproxy public key>
Endpoint            = <msgproxy public IP or name>:51820
AllowedIPs          = 10.77.0.1/32
PersistentKeepalive = 25
```

`PersistentKeepalive` keeps the tunnel open through NAT, so msgproxy can always reach a node that
has no public address of its own. If the nodes have public addresses and msgproxy does not, turn
it round: give the nodes a `ListenPort`, and put `Endpoint` and `PersistentKeepalive` in
msgproxy's `[Peer]` blocks.

## 4. Start it, everywhere

```bash
sudo systemctl enable --now wg-quick@wg0
sudo wg show                          # "latest handshake" appears once both ends are up
ping -c1 10.77.0.1                    # from a node
```

## 5. Firewall

On the msgproxy host:

```bash
sudo ufw allow 51820/udp                                   # WireGuard
sudo ufw allow 80/tcp                                      # nginx: redirect, Let's Encrypt
sudo ufw allow 443/tcp                                     # nginx: HTTPS for clients
sudo ufw allow 443/udp                                     # nginx: HTTP/3
sudo ufw allow in on wg0 to any port 8080 proto tcp        # webhooks from the nodes
sudo ufw deny 8080/tcp                                     # nobody else reaches msgproxy directly
```

On each node:

```bash
sudo ufw allow in on wg0 to any port 2785 proto tcp        # the gateway API, for msgproxy only
sudo ufw deny 2785/tcp
```

Docker publishes ports past `ufw`. Bind the published port to the WireGuard address instead of
all interfaces, in each compose file:

```yaml
# wa-gateway node
ports: ["10.77.0.11:2785:2785"]
# msgproxy (nginx reaches it on Docker's network). With compose.prod.yaml this is
# MSGPROXY_BIND=10.77.0.1:8080 in .env.
ports: ["10.77.0.1:8080:8080"]
```

A container that binds a WireGuard address must start after `wg-quick@wg0` (the address has to
exist). With systemd: `After=wg-quick@wg0.service` on the Docker service or the unit that runs
compose.

## 6. Tell each side the other's private address

msgproxy, for a node in `config.toml` or added with `msgproxy node add`:

```toml
public_url = "http://10.77.0.1:8080"     # where the nodes reach msgproxy

[[nodes]]
name     = "node-1"
base_url = "http://10.77.0.11:2785"
```

Plain `http` is fine here: WireGuard encrypts and authenticates everything between the two
machines.

Each node refuses webhooks to private addresses unless told otherwise (OpenWA's own protection
against being used to reach internal hosts). Allow msgproxy's address in the node's environment:

```bash
SSRF_ALLOWED_HOSTS=10.77.0.1
```

Without it msgproxy's webhook registration fails with `HTTP 400 … Destination address is not
allowed`; `msgproxy session list` shows that per session, and msgproxy tries again every
`registration.retry_secs`.

## 7. Check

```bash
curl -sS http://10.77.0.11:2785/api/health                 # from the msgproxy host: {"status":"ok",…}
curl -sS -m3 http://<node public IP>:2785/api/health       # from anywhere else: must time out
msgproxy node list                                         # circuit closed, last success just now
msgproxy session list                                      # WEBHOOK column: registered
```

## Adding a node later

1. Generate its keys; add a `[Peer]` block for it on the msgproxy host (`sudo wg syncconf wg0
   <(wg-quick strip wg0)` applies it without dropping the other tunnels).
2. Bring up `wg0` on the node, set `SSRF_ALLOWED_HOSTS`, start wa-gateway bound to its WireGuard
   address.
3. `msgproxy node add node-3 --base-url http://10.77.0.13:2785 …`. It is polled within
   `health.poll_interval_secs`; no restart.

## What this does and does not protect

- The gateway API key and the webhook secret still matter: they are what stops one compromised
  node from acting as another (each node has its own key and its own webhook URL and secret).
- A compromised node can reach msgproxy's port 8080 over the tunnel. Everything there needs
  either a tenant API key or that node's webhook signature.
- Tenant webhook deliveries leave msgproxy for the public internet, never through the tunnel:
  msgproxy refuses private addresses for them (`10.77.0.0/24` included) unless
  `webhooks.allow_private_addresses` is set. Leave it off, or a tenant could point its webhook at
  a node.
