# Hosting the page at claude.derek2403.win

Cloudflare Pages serves the static page, and Cloudflare Access decides who can open it.
First finish steps 1 to 3 of "Cloud mode" in the [main README](../../README.md). You need
the `derek2403.win` zone in your Cloudflare account, and Node for `npx wrangler`.

## 1. Build

From the repository root, every time:

```sh
CARGO_TARGET_DIR=target/ui trunk build --release
deploy/cloud/make-headers.sh
```

The second command writes `dist/_headers`, with a content security policy that lets the
page connect only to `*.ts.net`. It allows Trunk's start-up script by hash, and that
changes with each build, so an old file leaves the page blank.

## 2. Create the project and deploy

```sh
npx wrangler login
npx wrangler pages project create claude-deck --production-branch=main     # first time only
npx wrangler pages deploy dist --project-name=claude-deck --branch=main
```

Use the address that wrangler prints if `claude-deck.pages.dev` was already taken. Until
step 3 is done, anyone who finds that address can load the page. It contains no token or
data, but finish step 3 before signing in there.

Leave Web Analytics and other script-injecting features off for this site. The policy
blocks them.

## 3. Lock the pages.dev addresses

The project's own addresses bypass a rule on your domain, so protect them first.

1. **Workers & Pages** > the project > **Settings** > **Enable access policy**. This covers
   preview deployments only.
2. **Manage** on that policy > **Access** > **Applications** > the project > **Configure**.
   Under **Public hostname**, delete the `*` from **Subdomain** and save. If saving fails,
   change the application name. The policy now covers `claude-deck.pages.dev`.
3. Back in the project's settings, select **Enable access policy** again to restore the
   one for previews. **Access** > **Applications** should list both.
4. Check that the policies allow only your own email address.

## 4. Add the domain behind Access

1. **Zero Trust** > **Access controls** > **Applications** > **Create new application** >
   **Self-hosted and private**.
2. **Add public hostname**: subdomain `claude`, domain `derek2403.win`, no path.
3. Attach a policy with action **Allow** and an **Include** rule of **Emails** with your
   address. Do not use **Everyone** or "all valid emails". Access denies everyone else.
4. Choose how you sign in and the session duration, then **Create**.
5. **Workers & Pages** > the project > **Custom domains** > **Set up a custom domain** >
   `claude.derek2403.win`, and confirm the DNS record.

## 5. Check

These should redirect to a `cloudflareaccess.com` login, not return the page:

```sh
curl -sI https://claude.derek2403.win | grep -iE '^(HTTP|location)'
curl -sI https://claude-deck.pages.dev | grep -iE '^(HTTP|location)'
```

Then open the site in a private window and sign in. The browser console should show no
content security policy errors.

To update the page later, repeat step 1 and the last command of step 2. Redeploy whenever
you upgrade the daemon, so that both speak the same protocol.
