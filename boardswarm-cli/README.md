# Boardswarm command line client

A command line tool and ui for boardswarm. See the tool's `help` output for
all options.

## Setting up new accounts

The `auth` subcommand can be used to configure remote instances. To setup
an instance while authenticating against an OIDC server one can simply run:
```
$ boardswarm-cli  --instance <instance name> auth init  -u <instance url>
```

To authenticate with a static JWT token it can be passed on the command line as
well:
```
$ boardswarm-cli  --instance <instance name> auth init -u <instance url> --token-file <path to token file>
```

For more information see `boardswarm-cli auth --help`

## Boardswarm UI

The ui subcommand launches a tui:
```
$ boardswarm-cli ui <device name or id>
```

Without a device, the ui first shows a list of the server's devices to pick
from:
```
$ boardswarm-cli ui
```

The UI has the follow keyboard shortcuts:
* ^a q: Quit the ui
* ^a s: Switch to another device, picked from a list
* ^a o: Change the device to mode "on"
* ^a f: Change the device to mode "off"
* ^a r: Reset the device's power (same as changing mode to "off" then "on")
* ^a k: Scroll up
* ^a j: Scroll down
* ^a 0: Reset scrolling state
* ^a ^a: Send ^a to the console
