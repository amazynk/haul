# Security policy

Haul fetches files from servers it doesn't control, reads torrents, Metalink files and stream
manifests, takes links and cookies from a browser extension, and installs its own updates. Bugs
in any of those paths matter to us. Thank you for reporting them responsibly.

## Reporting a vulnerability

Please **do not open a public issue**. Report it privately through
[GitHub's private vulnerability reporting](https://github.com/amazynk/Haul/security/advisories/new),
or by email to [help@amazynk.com](mailto:help@amazynk.com) if you can't use GitHub.

Include the version, the platform, and the smallest link, file or steps that reproduce the
problem. Remove cookies, tokens and private URLs first. We aim to acknowledge a report within a
week, keep you updated while we fix it, and credit you in the advisory unless you prefer
otherwise.

## Scope

In scope:

- Writing outside the chosen download folder: a server-supplied file name, a torrent or
  Metalink entry, or a stream segment path that escapes the destination
- A download that is reported as verified when its checksum, signature or piece hashes don't
  match
- Weakened transport security: accepting an invalid TLS certificate or SSH host key without
  being asked to, or sending credentials to a host other than the one they were given for
- Cookies, passwords or tokens that end up in the task history, the startup queue, logs or
  crash reports
- The browser helper accepting messages from anything other than the Haul extension, or the
  extension sending more than the link, page and cookies the user asked it to hand over
- Another local user or an unpaired device on the network controlling the queue through the
  host's socket or the JSON-RPC interface
- An update or an optional tool that is installed without its checksum or signature being
  checked
- Crashes, hangs or unbounded memory use on crafted responses, torrents, Metalink files or
  manifests

Out of scope: issues that need a malicious local administrator or a compromised operating
system, and the behaviour of the optional external tools themselves (report those to their
projects).

## Supported versions

Fixes go into the latest release. There are no long-term support branches yet.
