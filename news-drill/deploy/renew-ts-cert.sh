#!/bin/bash
# Renew the Tailscale (Let's Encrypt) cert used by Caddy for the ts.net site.
set -e
cd "$(dirname "$0")"
/Applications/Tailscale.app/Contents/MacOS/Tailscale cert jins-mac-studio.tail35b462.ts.net
chmod 600 jins-mac-studio.tail35b462.ts.net.key
caddy reload --config "$HOME/Library/Application Support/CompanyOS/deploy/Caddyfile" --adapter caddyfile
echo "$(date): cert renewed and caddy reloaded"
