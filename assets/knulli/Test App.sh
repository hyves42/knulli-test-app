#!/bin/sh
APPDIR="/userdata/roms/ports/test-app"
cd "$APPDIR" || exit 1

exec $APPDIR/knulli-test-app > "$APPDIR/app.log" 2>&1
