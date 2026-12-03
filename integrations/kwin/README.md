# Open new windows on the primary screen

This KWin script moves newly created normal application windows to the primary
screen. It leaves already-open windows alone, excludes dialogs and utility
windows, and keeps the Ctrlboard panel (window title `Ctrlboard`) on its
configured touchscreen display.

## Install

On KDE Plasma, open Ctrlboard Settings → Display and select **Install helper**. Ctrlboard installs or upgrades the package, enables it for the current user, and asks KWin to reload.

Alternatively, from the Ctrlboard repository, install the script for your user:

```sh
kpackagetool6 --type=KWin/Script -i integrations/kwin/open-on-primary
```

Then open **System Settings → Window Management → KWin Scripts**, enable
**Open Windows on Primary Screen**, and apply the change. If the script does
not appear immediately, log out and back in, then enable it there.

You can enable an installed script from a terminal instead:

```sh
kwriteconfig6 --file kwinrc --group Plugins --key open-on-primaryEnabled true
qdbus6 org.kde.KWin /KWin reconfigure
```

## Select the primary output

The script uses `workspace.screens[0]` by default. If that is not your primary
monitor, edit `PRIMARY_OUTPUT_NAME` near the top of
`open-on-primary/contents/code/main.js` to the connector name shown in KDE
Display Configuration (for example, `DP-1`), then reinstall/update the script
and re-enable it if needed.

To remove it later:

```sh
kpackagetool6 --type=KWin/Script -r open-on-primary
```
