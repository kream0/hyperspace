# hyperspace: product requirements

hyperspace is a low-latency remote desktop from a Mac to a Windows PC, over
one encrypted UDP flow, with an optional relay that carries the session over
HTTPS for networks that let no UDP through. This file records what the owner
asked for and what was decided; the README describes how the apps behave, and
`releases/` what each version changed and how it was checked.

## Requests

| Date | Who | Request (their words) | Decision | Status | Commit |
|------|-----|-----------------------|----------|--------|--------|
| 2026-12-04 | owner | « ajoute le support pour copier coller (texte, images) » | Share copied text and images both ways between the Mac client and the PC host, inside the same encrypted session (direct or through the relay), with no new port and no relay change. On by default; `--no-clipboard` on either side turns it off, and the host's `--view-only` shares no clipboard. Copies an app marks private are not sent. Limits: 4 MiB of text and a 16 MiB PNG per copy. Logs show type and size only. Both sides need 0.4.0; with an older side the clipboard is off. | Implemented for 0.4.0; what was measured is in releases/0.4.0.md | v0.4.0 |

Commit: the tag of the version that delivered the request.
