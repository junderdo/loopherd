# How should a headless host sign in to the cloud authority?

Checked 2026-12-05 (LH-734) against workers-oauth-provider **v1.4.0**
(`d2949f30a5fc7d396bb2d922c8f0a6f9eab185a2`, 2026-11-25), its repo issues and
PRs, RFC 8628, RFC 8252, RFC 7009, the OAuth 2.1 draft (-13) and Cloudflare
docs. Source was read, not run; nothing below was built or probed.

## Bottom line

**The library has no device flow, and upstream closed its proposal as stale
and not currently planned.**
Recommend **(c) a pairing code minted from a signed-in session** as the
headless host's sign-in, matching D211's self-hosted `authority pair`. Build it
in the app's `defaultHandler` on the library's own helpers, so the library's
`/token` endpoint still issues and rotates the tokens. No fork is needed (read
from source, not built). Treat RFC 8628 (a) as a later add-on if standard
clients must connect, and loopback PKCE (b) as an optional convenience for
hosts that have a browser. Revocation works per grant (`listUserGrants` +
`revokeGrant`), but an open WebSocket survives it: the Durable Object must
close sockets itself and keep its own revocation record (see Revocation).

## Sources

All library paths are in `cloudflare/workers-oauth-provider` at v1.4.0.

- `src/oauth-provider.ts` `handleTokenRequest` (~L3292): "const supportedGrant
  = grantType === GrantType.AUTHORIZATION_CODE || grantType ===
  GrantType.REFRESH_TOKEN || (grantType === GrantType.TOKEN_EXCHANGE &&
  !!this.options.allowTokenExchangeGrant) || (grantType === GrantType.JWT_BEARER
  && !!this.options.enterpriseManagedAuthorization)". Anything else returns
  `unsupported_grant_type`. `enum GrantType` (L144) has those four values.
- `handleMetadataDiscovery` (~L3169): publishes `authorization_endpoint`,
  `token_endpoint`, `registration_endpoint`, `grant_types_supported`,
  `revocation_endpoint: tokenEndpoint`, `code_challenge_methods_supported`. No
  `device_authorization_endpoint`. A case-insensitive grep for "device" over
  `src/`, `README.md` and `docs/` finds only the DCR note below and three
  copies of a CIMD/loopback comment (`src/oauth-provider.ts` L1280 and L6800,
  `docs/authorization-server.md` L25).
- `src/oauth-capabilities.ts` L255 (DCR negotiation): a client "(VS Code
  declares `urn:ietf:params:oauth:grant-type:device_code` ...) is more useful
  registered for the supported subset". `CHANGELOG.md` 1.3.0 (#423): clients
  that request device-code are registered "for the supported subset"; "the
  token endpoint still refuses grants the client never got."
- `README.md` "Standards": lists RFCs 6750, 7009, 7591, 7636, 8414, 8693, 8707,
  9207, 9728 and OAuth 2.1 draft -13. 8628 is absent.
- Upstream issue #192 (closed NOT_PLANNED 2026-07-30), maintainer: "Closing as
  stale and not currently planned. We can reopen or file a fresh proposal if
  Device Authorization Grant becomes an active roadmap item." PR #194 (541
  additions, closed unmerged 2026-07-29): "closing this due to staleness. not
  needed atm." Its design: `deviceAuthorizationEndpoint`,
  `deviceVerificationEndpoint`, user codes `XXXX-XXXX`, device code stored by
  hash only, `slow_down` +5 s, and new helpers `getDeviceCodeByUserCode`,
  `approveDeviceCode`, `denyDeviceCode`. Issue #91 (headless): answered with
  `resolveExternalToken` (bring-your-own API key), not a flow. No open
  issue or PR mentions device flow.
- `docs/authorization-server.md` "PKCE and token lifecycle": "Public clients
  must use PKCE ..., and only the S256 method is accepted". "Refresh tokens
  rotate on use. The immediately previous token remains valid until its
  replacement is first used". `docs/advanced-configuration.md`: `accessTokenTTL`
  default 3,600 s (min 60); `refreshTokenTTL` default 30 days.
- `isValidRedirectUri` (~L6415): for loopback URIs "any port is allowed as long
  as scheme, host, path, and query match" (RFC 8252 §7.3). Auth codes live 600 s
  (`codeExpiresIn = 600`, ~L6857).
- RFC 8628 §3.3: the verification user interaction MUST start at
  `verification_uri` with the user supplying `user_code`. §3.5: "the client MUST
  wait at least the number of seconds specified by the "interval" ..., or 5
  seconds if none was provided"; `slow_down` adds 5 s. §5.1: "it is recommended
  that the server rate-limit user code attempts"; an 8-char base-20 code (~34.5
  bits) "would need to only allow 5 attempts" for 2^-32. §5.2: device code "a
  very high entropy code SHOULD be used". §5.4: "an attacker might send an email
  instructing the target user to visit the verification URL and enter the user
  code"; mitigate by telling the user they are authorizing a device and
  confirming "that the device is in their possession". §6.1: base-20 charset
  `BCDFGHJKLMNPQRSTVWXZ`.
- RFC 8252 §7.3: `http://127.0.0.1:{port}/{path}`; "The authorization server
  MUST allow any port". §8.3: "Clients should listen on the loopback network
  interface only"; `localhost` is NOT RECOMMENDED. §8.11: the RFC "makes no
  comment" on non-browser patterns; it does not cover device flow.
- RFC 7009 §2: "Implementations MUST support the revocation of refresh tokens
  and SHOULD support the revocation of access tokens". §2.1: the server
  "verifies whether the token was issued to the client making the revocation
  request". The request is client-initiated (the client holding the token).
- OAuth 2.1 draft -13 §4.4: device grant is shown only as an example extension
  grant; Appendix "Differences": "Refresh tokens for public clients must either
  be sender-constrained or one-time use".
- Cloudflare docs: KV "Changes may take up to 60 seconds or more to be visible
  in other global network locations" and negative lookups are cached
  (https://developers.cloudflare.com/kv/concepts/how-kv-works/). Durable
  Objects state API: `acceptWebSocket(ws, tags)`; "`getWebSockets` may still
  return WebSockets even after `ws.close` has been called"; a socket has at most
  10 tags of at most 256 characters
  (https://developers.cloudflare.com/durable-objects/api/state/);
  `serializeAttachment` "Maximum serialized size is 16,384 bytes"
  (https://developers.cloudflare.com/durable-objects/api/websockets/).

## What it would take to add RFC 8628

Missing today, per the sources above: a device-authorization endpoint,
`device_code`/`user_code` storage, `grant_type=...:device_code` at the token
endpoint, `authorization_pending`/`slow_down`/`expired_token` errors, and the
`device_authorization_endpoint` metadata field.

Pieces: (1) `POST` device endpoint returning `device_code`, `user_code`,
`verification_uri`, `expires_in`, `interval`; (2) KV records with expiry, keyed
by hash of device code plus an index by normalized user code (as #194 did); (3)
a verification page via `defaultHandler` that requires the signed-in user,
shows the device name, and approves or denies; (4) token-endpoint branch with
polling errors and per-code rate limits; (5) issuance reusing the grant/token
writers.

Outside the library: `tokenExchangeCallback` only runs for authorization_code
and refresh exchanges (docs/advanced-configuration.md), and the token endpoint
rejects unknown grant types before any callback, so (2), (4) and (5) cannot be
done by wrapping the library. The app could host its own device endpoint and
polling endpoint, and on approval call `completeAuthorization` (below), but then
the host is not speaking RFC 8628 to the library's `/token`. A true device
grant needs a fork or an upstream PR; #194 is a ~540-line starting point, but
the maintainer closed it as "not needed atm" (a fresh proposal is invited).

## Option comparison

| | (a) Device flow, RFC 8628 | (b) Loopback PKCE, RFC 8252 §7.3 | (c) Pairing code from signed-in session |
|---|---|---|---|
| Host needs | HTTPS to authority; show a short code; poll | Free local port and a browser, or SSH `-L` forward plus a browser elsewhere; PKCE | HTTPS to authority; a prompt to type the code |
| Phone/browser needs | Open verification URL, sign in, type code, confirm device | Sign in and consent in whichever browser opens the URL | Already signed in; tap "add host", read out a code or QR |
| UX steps | host prints code, user types it elsewhere, host polls, done | host prints URL, browser consents, redirect to `127.0.0.1` must reach host | phone shows code, user types it on the host, done |
| Security | Phishing of the code (§5.4), user-code brute force (§5.1), device-code entropy (§5.2); needs rate limits | Code interception by local apps (§8.1), mitigated by PKCE (S256 only here); loopback bound to 127.0.0.1 (§8.3) | Attacker-supplied code links the host to the attacker's account (login-CSRF analogue; inference, mitigate by showing the account name on the host before confirm); short TTL, single use, hashed storage, attempt limits |
| Fit with library | Not supported; fork or PR | Supported as is (loopback any-port match, S256 PKCE, public client `none`) | No library change; app mints and stores the code, then drives `completeAuthorization` + library `/token` |
| Fit with D211 | New mechanism | New mechanism | Same mental model as `authority pair` |

Notes on (c) (read from source, untested). Two steps, because
`completeAuthorization` (~L6751-6881) checks PKCE with
`validateAuthorizationPkce` and stores `codeChallenge` in the grant before it
returns, and its 600 s code TTL starts then. Public clients must use S256
(`docs/authorization-server.md`), and the host's challenge exists only once
the host redeems the code.

1. **Mint (phone, signed in).** The app's signed-in route mints a short,
   single-use pairing code and stores `{userId, props, scope, expiry}` under
   its hash. It does not call `completeAuthorization`.
2. **Redeem (host, not signed in).** The host sends the pairing code, its
   device name and a fresh S256 challenge. The app's redemption endpoint looks
   up and deletes the stored record, then calls `completeAuthorization({request,
   userId, metadata, scope, props, revokeExistingGrants:false})` with the
   stored `userId`/`props` and a caller-built `AuthRequest` carrying the host's
   challenge (the code re-validates client, redirect URI, response type and
   PKCE; it accepts a "reconstructed AuthRequest"). It returns `{redirectTo}`
   with a `code` query parameter (L6866), which the endpoint hands to the host.
3. The host exchanges `code` + verifier at the library's `/token`.

The redirect URI must be registered on a client, and the code is read out of
`redirectTo` by the app, so no request to that URI is ever made.

Notes on (b): the host needs a reachable browser, which SSH-only servers lack;
over SSH the user must forward the callback port, and RFC 8252 does not cover
that case. `localhost` is NOT RECOMMENDED; use `127.0.0.1`.

## Revocation

- **Grants versus tokens.** Storage keys are `grant:{userId}:{grantId}` and
  `token:{userId}:{grantId}:{id}`. A grant is the per-device authorization; it
  holds the refresh token (current and previous). Access tokens are separate
  records.
- **Per-device grants need care.** `completeAuthorization` defaults
  `revokeExistingGrants` to true for a registered (non-CIMD) client
  (`options.revokeExistingGrants ?? !isCimdClient`, ~L6805): it revokes the
  user's other grants for the same client and resource. A second host would
  sign out the first. Pass `revokeExistingGrants:false`, or register one client
  per device with `createClient`. This applies to (b) and (c); (a) would need
  the same choice. Store the device name in the grant `metadata`; it is
  returned unencrypted by `listUserGrants`.
- **Owner-initiated revoke** (phone: "remove this host"): `listUserGrants(userId)`
  then `revokeGrant(grantId, userId)`. `revokeGrant` lists and deletes every
  `token:{userId}:{grantId}:` key, then deletes the grant. A revoked grant
  cannot refresh.
- **RFC 7009.** Implemented, on the token endpoint: `revocation_endpoint:
  tokenEndpoint`. A request with `token` and no `grant_type` is a revocation.
  Refresh token: revokes the whole grant. Access token: revokes only that token.
  The token must belong to the calling client. Metadata omits
  `revocation_endpoint_auth_methods_supported`. This is for the host revoking
  itself (e.g. `loopherd authority leave`); the owner uses the helpers above.
- **Refresh rotation.** The refresh token rotates on use, but the previous
  token stays valid until its replacement is first used. OAuth 2.1 -13 allows
  one-time-use for public clients; the library's grace window is looser, and
  issue #43 ("Allowing the previous refresh token makes RT rotation useless")
  is open. Issues #214 (racy rotation on KV) and #420 (code exchangeable twice)
  are open.
- **Not instant.** Open issue #428: revocation "is not final" because KV is
  eventually consistent and exchange/refresh read-then-write can resurrect a
  deleted grant. Cloudflare KV can take 60 s or more to propagate.
- **Open WebSocket.** The library checks a bearer by reading only the token
  record (resource-server path, ~L5165-5260); it checks no grant and has no
  revocation callback. So deleting a grant does not touch a socket already
  accepted by the Durable Object, and an access token already issued stays
  valid until it expires or its record is deleted (default 1 h). What the
  authority must do (design inference, not a library feature):
  1. Tag each socket with its grant, e.g. `acceptWebSocket(ws, ["grant:<id>"])`
     (<=10 tags, <=256 chars each), or keep the id in an attachment
     (<=16,384 bytes) along with the token's `expiresAt`.
  2. Make the revoke path one app function: call `revokeGrant`, then tell the
     herd's Durable Object, which closes `getWebSockets(tag)`. Do not rely on
     `getWebSockets` going empty immediately after `close`.
  3. Keep a revocation set in Durable Object storage (strongly consistent) and
     check it on connect and on each reconnect, to cover the KV lag in #428.
  4. Close or re-authenticate sockets at `expiresAt`; the library will not.

## Unconfirmed

- Whether route (c) works as described end to end, including calling
  `completeAuthorization` from a route that is not signed in, with a `userId`
  and `props` stored at mint time. `completeAuthorization`,
  `isValidRedirectUri` and the code-exchange path were read, not run; that a
  synthetic redirect URI plus a caller-built `AuthRequest` passes
  `validateRedirectUri` for every client type is unchecked.
- Whether the maintainers would accept a device-flow PR now. Only the closure
  of #192/#194 is known; no later statement of intent was found.
- Exact line numbers are for v1.4.0 and drift; use the function names.
- Which Cloudflare KV propagation time applies in practice for revocation (docs
  say "60 seconds or more"; no measured figure).
- WebSocket handling is inferred from the Cloudflare Durable Object docs and
  the library's token validation. Neither describes revoking an OAuth grant
  against an open Durable Object socket. Two summarized fetches of the
  Cloudflare docs disagreed on `serializeAttachment` size (2,048 vs 16,384
  bytes); the API page's 16,384 is used.
- Phone sign-in itself (how the mobile page signs in before it can mint
  pairing codes) is out of scope here and not researched.
- The OAuth 2.1 draft cited is -13 (May 2025), the version the library's
  README cites; a newer draft was not checked.
