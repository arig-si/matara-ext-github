"use strict";

const element = (id) => document.getElementById(id);

// Keep the Owner capability out of browser history, requests, and referrers.
const fragment = new URLSearchParams(location.hash.slice(1));
if (location.hash) {
  history.replaceState(null, "", location.pathname);
}
const ownerKey = fragment.get("key");
const message = element("message");

async function request(path, options = {}) {
  const response = await fetch(path, {
    ...options,
    mode: "same-origin",
    credentials: "same-origin",
    cache: "no-store",
    redirect: "error",
  });
  if (response.status === 403) {
    throw new Error("Open the Owner link from Matara to start a new session.");
  }
  if (!response.ok) {
    throw new Error(await response.text());
  }
  return response.status === 204 ? null : response.json();
}

function organisationChanged() {
  const organisation = element("account").value === "organisation";
  element("organisation").hidden = !organisation;
  element("organisation-handle").required = organisation;
}

element("account").addEventListener("change", organisationChanged);

element("chooser").addEventListener("submit", async (event) => {
  event.preventDefault();
  const button = element("continue");
  button.disabled = true;
  message.textContent = "";
  try {
    const account = element("account").value;
    const payload = account === "organisation"
      ? { account, login: element("organisation-handle").value }
      : { account };
    const manifest = await request("/owner/manifest", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    });
    const form = document.createElement("form");
    form.method = "POST";
    form.action = manifest.action;
    for (const name of ["manifest", "state"]) {
      const input = document.createElement("input");
      input.type = "hidden";
      input.name = name;
      input.value = manifest[name];
      form.append(input);
    }
    document.body.append(form);
    form.submit();
  } catch (error) {
    message.textContent = error.message;
    button.disabled = false;
  }
});

function installationCard(installation) {
  const card = document.createElement("article");
  const heading = document.createElement("h3");
  heading.textContent = installation.account;
  card.append(heading);

  let status;
  if (installation.suspended) {
    status = "Installation suspended.";
  } else if (!installation.repository_scope_supported) {
    status = "This installation does not support repository-scoped tokens.";
  } else if (installation.repositories.length === 0) {
    status = "No repositories available.";
  }

  if (status) {
    const paragraph = document.createElement("p");
    paragraph.textContent = status;
    card.append(paragraph);
  } else {
    const repositories = document.createElement("ul");
    for (const repository of installation.repositories) {
      const item = document.createElement("li");
      item.textContent = repository.full_name;
      repositories.append(item);
    }
    card.append(repositories);
  }
  return card;
}

async function refreshInstallations() {
  const refresh = element("refresh");
  const note = element("installation-note");
  const list = element("installations");
  refresh.disabled = true;
  list.replaceChildren();
  note.textContent = "Loading installations…";
  try {
    const installations = await request("/owner/installations");
    note.textContent = installations.length ? "" : "Install the App on GitHub, then refresh to see its repositories.";
    list.replaceChildren(...installations.map(installationCard));
  } catch (error) {
    note.textContent = error.message;
  } finally {
    refresh.disabled = false;
  }
}

element("refresh").addEventListener("click", refreshInstallations);

async function start() {
  if (ownerKey) {
    await request("/owner/session", {
      method: "POST",
      headers: { Authorization: `Bearer ${ownerKey}` },
    });
  }
  const status = await request("/owner/status");
  message.textContent = "";
  if (status.app) {
    element("app").textContent = status.app.name;
    element("install").href = status.install_url;
    element("connected").hidden = false;
    await refreshInstallations();
  } else {
    organisationChanged();
    element("setup").hidden = false;
  }
}

start().catch((error) => { message.textContent = error.message; });
