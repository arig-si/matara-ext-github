const form = document.querySelector("form");

form.addEventListener("submit", () => {
  const login = document.getElementById("organization").value.trim();
  const account = login ? `/organizations/${encodeURIComponent(login)}` : "";
  const { search } = new URL(form.action);
  form.action = `https://github.com${account}/settings/apps/new${search}`;
});
