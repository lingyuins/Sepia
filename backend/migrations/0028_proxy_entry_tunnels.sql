-- Tunnel entries: airport protocols (vmess/vless/trojan/ss) served through a
-- local sing-box sidecar. The outbound spec is encrypted at rest exactly like
-- entry credentials; local_port is the loopback SOCKS inlet the supervisor
-- assigns. Plain http/socks entries keep NULL spec/port and connect directly.
ALTER TABLE proxy_entries ADD COLUMN tunnel_nonce TEXT;
ALTER TABLE proxy_entries ADD COLUMN tunnel_ciphertext TEXT;
ALTER TABLE proxy_entries ADD COLUMN local_port INTEGER;