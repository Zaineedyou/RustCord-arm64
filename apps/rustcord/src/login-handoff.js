// Adapted from Serein (crates/platform/src/login-handoff.js), MIT OR Apache-2.0.
// Runs only in RustCord's own, freshly created (incognito) login webview.
// Discord performs the entire login / 2FA / captcha / passkey / QR flow itself.
// This only picks up the session token Discord gives its own page (from the
// login response, or the Authorization header the page then sends to Discord's
// API) and hands it to RustCord over the webview's private IPC channel.
(() => {
  if (window !== window.top || location.origin !== "https://discord.com") return;
  const capability = "__RUSTCORD_LOGIN_CAPABILITY__";
  let delivered = false;
  const apiPath = value => {
    try {
      const url = new URL(value, location.href);
      return url.origin === "https://discord.com" && /^\/api\/v\d+\//.test(url.pathname) ? url.pathname : null;
    } catch { return null; }
  };
  const allowed = value => apiPath(value) !== null;
  // Login endpoints (password, passkey/WebAuthn, MFA, QR ticket) answer with the token.
  const isAuth = value => /^\/api\/v\d+\/(auth\/|users\/@me\/remote-auth\/login)/.test(apiPath(value) || "");

  // Discord's page reports what you do on it: its "science" events, metrics
  // and error reports. RustCord sends none of that anywhere else, and not from
  // this page either. Those requests end the way they do behind a content
  // blocker (a failed request, which the page is built to shrug off); nothing
  // leaves the PC. Signing in itself is untouched.
  const isTracking = value => {
    try {
      const url = new URL(value, location.href);
      return url.origin === "https://discord.com" && /^\/(api\/v\d+\/(science|metrics)|error-reporting-proxy)(\/|$)/.test(url.pathname);
    } catch { return false; }
  };
  const failLocally = xhr => setTimeout(() => {
    try {
      Object.defineProperty(xhr, "readyState", { value: 4, configurable: true });
      Object.defineProperty(xhr, "status", { value: 0, configurable: true });
      for (const type of ["readystatechange", "error", "loadend"]) xhr.dispatchEvent(new ProgressEvent(type));
    } catch {}
  }, 0);

  // Status lines for RustCord: `diag` goes to its log, `note` is also shown
  // above the page. Never credential data.
  const post = kind => message => { try { window.ipc.postMessage(kind + capability + String(message).slice(0, 300)); } catch {} };
  const diag = post("diag:");
  const note = post("note:");

  const deliver = value => {
    if (delivered || typeof value !== "string" || value.length < 16 || value.length > 2048 || /\s/.test(value)) return;
    delivered = true;
    diag("signed in");
    window.ipc.postMessage(capability + value);
  };
  // Look at a login response: token → done; otherwise say what Discord wants.
  const inspectAuth = (status, text) => {
    let data = null;
    try { data = JSON.parse(text); } catch { return; }
    if (!data || typeof data !== "object") return;
    if (typeof data.token === "string") return deliver(data.token);
    if (data.mfa === true) return diag("Discord asked for a 2FA code");
    if (data.captcha_key) return diag("Discord asked for a captcha");
    if (status >= 400) diag("Discord answered " + status + " " + (data.message || ""));
  };

  // XMLHttpRequest (Discord's page mostly uses this).
  const urls = new WeakMap();
  const open = XMLHttpRequest.prototype.open;
  const send = XMLHttpRequest.prototype.send;
  const setHeader = XMLHttpRequest.prototype.setRequestHeader;
  XMLHttpRequest.prototype.open = function(method, url, ...rest) {
    urls.set(this, String(url));
    return open.call(this, method, url, ...rest);
  };
  XMLHttpRequest.prototype.setRequestHeader = function(name, value) {
    if (allowed(urls.get(this)) && String(name).toLowerCase() === "authorization") deliver(value);
    return setHeader.call(this, name, value);
  };
  XMLHttpRequest.prototype.send = function(...args) {
    if (isTracking(urls.get(this))) { failLocally(this); return; }
    if (isAuth(urls.get(this))) {
      this.addEventListener("load", () => {
        try { inspectAuth(this.status, typeof this.response === "string" ? this.response : this.responseText); } catch {}
      });
    }
    return send.apply(this, args);
  };

  // fetch.
  const originalFetch = window.fetch;
  window.fetch = function(input, init) {
    const url = input instanceof Request ? input.url : input;
    if (isTracking(url)) return Promise.reject(new TypeError("Failed to fetch"));
    if (allowed(url)) {
      const headers = new Headers(init?.headers ?? (input instanceof Request ? input.headers : undefined));
      deliver(headers.get("authorization"));
    }
    const result = originalFetch.apply(this, arguments);
    if (isAuth(url)) {
      result.then(resp => resp.clone().text().then(text => inspectAuth(resp.status, text))).catch(() => {});
    }
    return result;
  };

  // (Beacons are how a page reports on its way out. A refused one is `false`.)
  if (navigator.sendBeacon) {
    const beacon = navigator.sendBeacon.bind(navigator);
    navigator.sendBeacon = (url, data) => isTracking(url) ? false : beacon(url, data);
  }

  // Passkeys. In this embedded engine, passkey *autofill* ("conditional mediation")
  // doesn't wait for you to pick a passkey: it answers immediately, Discord rejects
  // that ("Credential not discoverable or invalid") and the page's passkey sign-in
  // gets stuck. So tell the page autofill isn't available; the "sign in with a
  // passkey" link (a normal Windows Hello prompt) still works.
  if (window.PublicKeyCredential) {
    try { PublicKeyCredential.isConditionalMediationAvailable = () => Promise.resolve(false); } catch {}
    const caps = PublicKeyCredential.getClientCapabilities;
    if (typeof caps === "function") {
      try {
        PublicKeyCredential.getClientCapabilities = () =>
          caps.call(PublicKeyCredential).then(c => Object.assign({}, c, { conditionalGet: false }));
      } catch {}
    }
  }
  if (navigator.credentials && navigator.credentials.get) {
    const get = navigator.credentials.get.bind(navigator.credentials);
    navigator.credentials.get = function(options) {
      const passkey = !!(options && options.publicKey);
      // "conditional" = the page's silent autofill request; "modal" = the passkey link.
      const auto = !!(options && options.mediation === "conditional");
      if (passkey && auto) {
        // Decline autofill the way a browser does when you dismiss it, so the
        // page moves on (and keeps the passkey link enabled).
        return Promise.reject(new DOMException("Passkey autofill isn't available.", "NotAllowedError"));
      }
      if (passkey) diag("passkey: waiting for Windows Hello");
      return get(options).then(result => {
        if (passkey) diag(result ? "passkey accepted" : "passkey: Windows returned no passkey");
        return result;
      }, error => {
        const name = error && error.name;
        if (passkey) {
          // Closing the Windows Hello prompt is a NotAllowedError: nothing to report.
          const report = name === "NotAllowedError" || name === "AbortError" ? diag : note;
          report("Passkey sign-in failed: " + name + " " + (error && error.message || ""));
        }
        throw error;
      });
    };
  }
  addEventListener("DOMContentLoaded", () => {
    if (typeof PublicKeyCredential === "undefined") note("Passkeys aren't available here. Log in with the QR code or your email and password.");
  });
})();
