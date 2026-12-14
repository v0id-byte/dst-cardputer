#!/bin/sh
# Install the dst launcher app on a Cardputer Zero (run on the device, from
# this directory). dst itself is installed by tools/deploy/deploy.sh.
#
#   sudo apt install dtach      # optional: without it dst cannot run detached
#   sh install.sh
set -eu
here=$(cd "$(dirname "$0")" && pwd)
APP=/usr/share/APPLaunch

sudo install -m 755 "$here/dst-app" /usr/local/bin/dst-app
sudo install -d "$APP/share/images" "$APP/applications"
sudo install -m 644 "$here/dst.png" "$APP/share/images/dst.png"
# The launcher watches this directory (inotify); the icon must be in place first.
sudo install -m 644 "$here/dst.desktop" "$APP/applications/dst.desktop"

command -v dtach >/dev/null 2>&1 \
    || echo "note: dtach not found; DeepSeek TUI will run dst in the foreground only (sudo apt install dtach)"
echo "installed: /usr/local/bin/dst-app, $APP/applications/dst.desktop, $APP/share/images/dst.png"
