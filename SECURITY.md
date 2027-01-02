# Security

## Report a problem

Please don't describe a security problem in a public issue. Use **[Report a vulnerability](https://github.com/CyberOwl7/Beckon/security/advisories/new)** on this repository's Security page: only the maintainer sees it. If GitHub doesn't offer that, open an issue that says you found a security problem and nothing about what it is, and you will be asked for the details in private.

Helpful: the version (`beckon --version`), what someone could do with it, and how to make it happen.

Only the [latest release](https://github.com/CyberOwl7/Beckon/releases/latest) gets fixes. Beckon updates itself, or tells you, unless you turned that off.

## What to expect of Beckon

- It runs with your normal rights and never asks for administrator rights for itself. It sees keys and mouse clicks, because its shortcuts and gestures need that, but it doesn't save or send what you type.
- It goes online for two things only, which are listed under [What Beckon sends](README.md#what-beckon-sends).
- It only installs an update that is signed with the publisher's key or its spare (`packaging/update-key.txt`). That key is on the publisher's PC, not on GitHub, so someone who got into the GitHub account could not push a changed Beckon to you. Your first download has no such check.
- Other programs that run under your account can change Beckon's files and settings, as they can with any program installed for one account. That is not something Beckon can prevent.
