#!/usr/bin/env bash
# One-shot deploy of the liquidation recorder on the VM (run ON the VM, as azureuser).
# It only reads public chain data over a free websocket; no keys, no funds, no paid credits.
set -euo pipefail

cd ~/solanabot
git pull -q origin main
source ~/.cargo/env
cargo build --release --bin solbot-liq-recorder

mkdir -p ~/solanabot-liq/logs/liq
sudo cp deploy/solbot-liq-recorder.service /etc/systemd/system/solbot-liq-recorder.service
sudo systemctl daemon-reload
sudo systemctl enable --now solbot-liq-recorder.service
sleep 5
systemctl is-active solbot-liq-recorder.service
tail -n 5 ~/solanabot-liq/logs/recorder.log
