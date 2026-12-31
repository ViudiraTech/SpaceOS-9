#!/bin/sh
#
#       user/desktop/assets/session.sh
#       SPUI user session started by DDM after authentication
#
#       2026/11/01 By JiTianYu391
#       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
#

# DDM has already started Xorg, created the per-user Xauthority file and set
# HOME, USER, LOGNAME, SHELL, DISPLAY, XAUTHORITY and XDG_RUNTIME_DIR.  This
# script must not start another X server and must not run anything as root.

export PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin
export XDG_CURRENT_DESKTOP="${XDG_CURRENT_DESKTOP:-SPUI}"
if [ -r /etc/profile.d/spime.sh ]; then
    . /etc/profile.d/spime.sh
fi

# XDG autostart entries are started by the shell (SPUI), which also picks up
# entries that a package installs while the session is running.

if [ -z "$DBUS_SESSION_BUS_ADDRESS" ] && [ -x /usr/bin/dbus-run-session ]; then
    exec /usr/bin/dbus-run-session -- /usr/bin/spui shell
fi
exec /usr/bin/spui shell
