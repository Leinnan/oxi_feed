# Google Reader API

oxi_feed implements the subset of the Google Reader API that FreshRSS exposes
and that current clients use. It is mounted twice:

- `/api/greader`
- `/api/greader.php` — the FreshRSS path, so apps set up for FreshRSS work
  unchanged.

All paths below are relative to either base.

## Authentication

```
POST /accounts/ClientLogin   Email=<username>&Passwd=<API password>
```

Parameters may also be sent in the query string. The API password is set in
**Settings**; the web password is never accepted. Success returns
`text/plain`:

```
SID=<token>
LSID=null
Auth=<token>
```

Failure returns `401` with `Error=BadAuthentication`. Failed logins share the
throttle of the web login (five failures lock the identity for 15 minutes).

Every other call sends `Authorization: GoogleLogin auth=<token>`. Tokens are
stored hashed and revoked when the API password changes or is removed, or
when an administrator disables the account.

`GET /reader/api/0/token` returns the write token `T`. Write calls accept a
missing `T` (several clients never send it, and the authorization header is
never attached by browsers on their own, so there is no CSRF exposure) but
reject a wrong one with `401`.

## Identifiers

| Kind | Form |
| --- | --- |
| Reading list | `user/-/state/com.google/reading-list` |
| Starred | `user/-/state/com.google/starred` |
| Read state | `user/-/state/com.google/read` |
| Feed | `feed/<id>` (subscribing also accepts `feed/<url>`) |
| Label | `user/-/label/<name>`: a folder (category) or a user label on items |
| Item | `tag:google.com,2005:reader/item/<16 hex digits>` or the decimal id |

`user/<number>/…` is accepted as a synonym of `user/-/…`.

## Endpoints

| Method | Path | Notes |
| --- | --- | --- |
| GET | `/reader/api/0/user-info` | `userId`, `userName` |
| GET | `/reader/api/0/token` | write token |
| GET | `/reader/api/0/subscription/list` | feeds with their label, `url`, `htmlUrl`, `iconUrl` |
| POST | `/reader/api/0/subscription/edit` | `ac=subscribe\|unsubscribe\|edit`, repeated `s`, `t` title, `a`/`r` label |
| POST | `/reader/api/0/subscription/quickadd` | `quickadd=<url>`; fetches and autodiscovers |
| GET | `/reader/api/0/subscription/export` | OPML |
| GET | `/reader/api/0/tag/list` | starred state, one `folder` per category, one `tag` per user label |
| GET | `/reader/api/0/unread-count` | per feed, per label, reading list; `max` = total |
| GET | `/reader/api/0/stream/contents/<stream>` | items with content; stream id may be URL-encoded |
| GET | `/reader/api/0/stream/contents?s=<stream>` | same |
| GET/POST | `/reader/api/0/stream/items/ids?s=<stream>` | `itemRefs` with decimal ids |
| GET/POST | `/reader/api/0/stream/items/contents` | repeated `i` (any id form), up to 1000 |
| POST | `/reader/api/0/edit-tag` | repeated `i`; `a`/`r` = read, starred, `kept-unread`, `user/-/label/<name>` |
| POST | `/reader/api/0/mark-all-as-read` | `s` stream, `ts` (µs; s and ms tolerated) |
| POST | `/reader/api/0/rename-tag` | `s` old label, `dest` new label (folder and/or user label; merges when it exists) |
| POST | `/reader/api/0/disable-tag` | `s` label; a folder's feeds become uncategorized, a user label is removed from its items |

### Stream parameters

| Parameter | Meaning |
| --- | --- |
| `n` | page size (default 20, max 1000) |
| `c` | continuation from the previous page |
| `r=o` | oldest first (default newest first) |
| `ot` / `nt` | only items stored at/after `ot`, before `nt` (Unix seconds) |
| `xt=user/-/state/com.google/read` | unread only |
| `it=user/-/state/com.google/read` | read only |
| `it=user/-/state/com.google/starred` | starred only |

Items are ordered by publication time. `timestampUsec` and `crawlTimeMsec`
report when the server stored the item, which is what `ot`/`nt` and
`mark-all-as-read`'s `ts` compare against, so entries that arrive with an old
publication date are still picked up by incremental syncs and are not marked
read by a mark-all issued before they arrived.

A label stream holds the entries of the folder with that name plus the
entries labelled with it. Items list their folder and their user labels in
`categories`; `unread-count` includes user labels. Subscribers who chose
*Load full articles* receive the extracted article as `summary.content`.

## Not supported

Broadcast/like states, `stream/details`, and the Fever API (planned).
