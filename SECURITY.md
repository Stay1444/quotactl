# Security

`quotactl` stores OAuth credentials locally so it can refresh account quota.

Current storage behavior:

- Credentials are stored in plaintext JSON.
- On Unix, the config directory is written as `0700`.
- On Unix, the credentials file is written as `0600`.

This protects against accidental reads by other local users, but it is not equivalent to an OS keychain.

Do not publish, sync, or share:

```text
~/.config/quotactl/accounts.json
```

If that file is exposed, revoke the affected provider sessions or tokens.

## Reporting Issues

Please report security issues privately if the project has a private contact configured. If no private contact is available, open a minimal issue that does not include tokens, cookies, account ids, HAR files, or logs containing credentials.
