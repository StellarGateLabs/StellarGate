/* Admin-only merchant and API-key management. */
(() => {
  "use strict";
  const $ = id => document.getElementById(id);
  let secret = null;
  let revision = 0;
  let busy = false;
  let merchant = null;

  function hideKey() {
    $("new-key-value").textContent = "";
    $("new-key").hidden = true;
    $("hide-key").hidden = true;
  }

  function signOut() {
    secret = null; merchant = null; revision++;
    $("admin-secret").value = ""; $("merchant-id").value = ""; $("key-label").value = "";
    $("admin-output").replaceChildren(); hideKey();
    $("issue-form").hidden = true; $("admin-app").hidden = true; $("admin-gate").hidden = false;
    $("admin-status").textContent = "No merchant selected."; $("admin-error").hidden = true;
  }

  async function request(method, path, body) {
    const generation = revision;
    const response = await fetch("/v1" + path, {
      method, credentials: "omit", cache: "no-store", redirect: "error",
      headers: { "X-Admin-Secret": secret, "Content-Type": "application/json", Accept: "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    if (generation !== revision) throw new Error("Session ended.");
    let result = null;
    try { result = await response.json(); } catch (_) { /* empty error body */ }
    if (response.status === 401) {
      signOut(); throw new Error(result && result.error || "Admin secret rejected. Please sign in again.");
    }
    if (response.status === 403 && result && result.code === "provisioning_disabled") {
      // Hide the sign-in form and show a persistent banner instead of cycling back to the form.
      $("admin-gate").hidden = true;
      const banner = $("provisioning-disabled-notice");
      if (banner) banner.hidden = false;
      throw new Error("Merchant provisioning is disabled on this gateway (ADMIN_PROVISIONING_SECRET is not set).");
    }
    if (response.status === 403) {
      signOut(); throw new Error(result && result.error || "Access denied.");
    }
    if (!response.ok) throw new Error(result && (result.error || result.code) || "Request failed (" + response.status + ").");
    return result;
  }

  async function run(action) {
    if (busy) return;
    busy = true;
    document.querySelectorAll('button[type="submit"]').forEach(button => { button.disabled = true; });
    try { await action(); }
    catch (error) {
      const target = secret ? $("admin-status") : $("admin-error");
      target.textContent = error.message; target.hidden = false;
    } finally {
      busy = false;
      document.querySelectorAll('button[type="submit"]').forEach(button => { button.disabled = false; });
    }
  }

  async function list(id) {
    const data = await request("GET", "/merchants/" + encodeURIComponent(id) + "/keys");
    merchant = id;
    $("admin-output").replaceChildren();
    for (const key of data.keys || []) {
      const item = document.createElement("li");
      const description = document.createElement("span");
      description.textContent = (key.label || "Unlabelled") + " · " + key.prefix + " · " + (key.revoked_at ? "Revoked" : key.expired ? "Expired" : "Active") +
        " · created " + new Date(key.created_at).toLocaleString() +
        " · last used " + (key.last_used_at ? new Date(key.last_used_at).toLocaleString() : "never") +
        (key.expires_at ? " · " + (key.expired ? "expired " : "expires ") + new Date(key.expires_at).toLocaleString() : "") +
        (key.revoked_at ? " · revoked " + new Date(key.revoked_at).toLocaleString() : "");
      item.appendChild(description);
      if (key.active) {
        const button = document.createElement("button");
        button.type = "button"; button.textContent = "Revoke";
        button.addEventListener("click", () => {
          if (!window.confirm("Revoke this key immediately? Applications using it will lose access.")) return;
          run(async () => { hideKey(); await request("DELETE", "/merchants/" + encodeURIComponent(id) + "/keys/" + encodeURIComponent(key.key_id)); await list(id); });
        });
        item.appendChild(button);
      }
      $("admin-output").appendChild(item);
    }
    $("admin-status").textContent = (data.keys || []).length + " keys for " + id;
    $("issue-form").hidden = false; $("admin-app").hidden = false; $("admin-gate").hidden = true;
  }

  function showIssuedKey(value) {
    $("new-key-value").textContent = value;
    $("new-key").hidden = false; $("hide-key").hidden = false;
  }

  $("admin-form").addEventListener("submit", event => {
    event.preventDefault(); secret = $("admin-secret").value.trim(); $("admin-secret").value = "";
    if (!secret) return;
    revision++; $("admin-gate").hidden = true; $("admin-app").hidden = false;
    $("admin-status").textContent = "Enter a merchant ID to verify your secret and list keys."; $("merchant-id").focus();
  });

  // On load, probe the admin endpoint with no secret to detect provisioning_disabled early.
  // A 403 provisioning_disabled means we should show the disabled notice instead of the login form.
  (async () => {
    try {
      const response = await fetch("/v1/merchants", {
        method: "GET", credentials: "omit", cache: "no-store",
        headers: { "Accept": "application/json" },
      });
      if (response.status === 403) {
        let result = null;
        try { result = await response.json(); } catch (_) {}
        if (result && result.code === "provisioning_disabled") {
          $("admin-gate").hidden = true;
          $("provisioning-disabled-notice").hidden = false;
        }
      }
    } catch (_) { /* network error — leave the form visible so the user can try */ }
  })();
  $("merchant-form").addEventListener("submit", event => {
    event.preventDefault(); hideKey(); merchant = null; $("issue-form").hidden = true;
    const id = $("merchant-id").value.trim(); if (id) run(() => list(id));
  });
  $("new-merchant").addEventListener("click", () => run(async () => {
    hideKey();
    const result = await request("POST", "/merchants", {});
    $("merchant-id").value = result.merchant_id;
    showIssuedKey(result.api_key);
    await list(result.merchant_id);
  }));
  $("issue-form").addEventListener("submit", event => {
    event.preventDefault(); if (!merchant) return;
    const id = merchant;
    run(async () => {
      hideKey();
      const result = await request("POST", "/merchants/" + encodeURIComponent(id) + "/keys", { label: $("key-label").value.trim() || null });
      showIssuedKey(result.api_key); $("key-label").value = ""; await list(id);
    });
  });
  $("copy-key").addEventListener("click", async () => {
    await navigator.clipboard.writeText($("new-key-value").textContent);
    $("copy-key").textContent = "Copied";
  });
  $("hide-key").addEventListener("click", hideKey);
  $("admin-sign-out").addEventListener("click", signOut);
  window.addEventListener("pagehide", signOut);
})();
