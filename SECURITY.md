# Security

## Report a problem

Please don't open a public issue. Use **Report a vulnerability** on the repository's [Security page](https://github.com/drjzlyan/karta/security); only the maintainer sees it. Say what an attacker can do, how to repeat it, and which version (`karta --version`). Leave out your own keys and messages.

Karta is maintained by one person. Expect a first answer within a week. You are credited in the release notes if you want to be.

## Supported versions

Only the latest release gets fixes. Update by installing again.

## What Karta protects against

Agents read web pages, files and messages written by strangers, and a model can be fooled by them. Karta assumes that it sometimes is, and limits what a fooled agent can do:

- It can't contact a site you haven't approved with an address or a command of its own making. The one exception is npm's registry, which works from the start so that packages install, and which also accepts uploads.
- It can't reach this machine's services, your home network or your tailnet, apart from devices you listed.
- The model never sees your keys, only names like `secret://github`. A command gets the key itself, but only after you approve that command.
- Its commands can't see your home folder, and every risky action asks you.
- What it learned from outside text is labelled, and doesn't replace what you said.

A way around one of these is a security problem, even if the model has to be fooled first. So is anything that lets someone other than the owner talk to an agent, open the console or read a key.

## What it doesn't protect against

- You, root on the machine, your AI provider, Telegram or Tailscale. They see what passes through them.
- An approved site: it can receive anything.
- Commands on macOS, or on Linux without a working bubblewrap. There, each command asks first, but one you allow can reach everything.

The README lists the known gaps under [Safety, and its limits](README.md#safety-and-its-limits). Those are not secrets, but a better way to close one is welcome.

## Check a download

Releases made after v0.1.0-rc.7 come with a signed proof that this repository's workflow built them:

```sh
gh attestation verify karta-x86_64-unknown-linux-gnu.tar.gz --repo drjzlyan/karta
```
