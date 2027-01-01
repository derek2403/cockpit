// Shows what the daemon pushes (crates/daemon/src/push.rs) and opens the chat on a click.
// It handles no requests and caches nothing.

addEventListener("install", () => skipWaiting());
addEventListener("push", (event) => event.waitUntil(show(event.data)));
addEventListener("notificationclick", (event) => {
  event.notification.close();
  event.waitUntil(open(event.notification.data));
});

const windows = () => clients.matchAll({ type: "window", includeUncontrolled: true });

async function show(data) {
  let message = {};
  try {
    message = data.json();
  } catch {
    // Browsers expect a notification for every push.
  }
  const { title = "A chat has finished", body = "", folder, session_id, terminal } = message;
  const watching =
    !message.question && session_id &&
    (await windows()).some((page) => page.focused && page.visibilityState === "visible");
  // The page in front of the user has rung already.
  if (watching && !(await isApple())) return;
  await registration.showNotification(title, {
    body,
    icon: "/icons/icon-192.png",
    tag: session_id,
    renotify: Boolean(session_id) && !watching,
    silent: Boolean(watching),
    data: {
      chat: session_id
        ? `#/${encodeURIComponent(folder)}/${session_id}`
        : terminal && `#/${encodeURIComponent(folder ?? "")}`,
      terminal,
    },
  });
}

// Apple ends a subscription whose pushes show nothing.
async function isApple() {
  const subscription = await registration.pushManager.getSubscription();
  return !subscription || new URL(subscription.endpoint).hostname.endsWith(".push.apple.com");
}

async function open(data) {
  // Those shown by an older version of this file have only the chat.
  const { chat, terminal } = typeof data === "string" ? { chat: data } : (data ?? {});
  const pages = await windows();
  const page = pages.find((page) => page.visibilityState === "visible") ?? pages[0];
  if (page) {
    try {
      await page.focus();
      if (chat) page.postMessage({ chat, terminal });
      return;
    } catch {
      // Not allowed to come to the front.
    }
  }
  await clients.openWindow(`/${terminal ? `?terminal=${terminal}` : ""}${chat ?? ""}`);
}
