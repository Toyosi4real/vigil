// The page shown to a browser that is not signed in. The address stays as it was, so signing in leads to the page asked for.
const key = document.getElementById("key"), go = document.getElementById("go"), said = document.getElementById("said");
function say(text) {
  const note = document.createElement("div");
  note.className = "note err";
  note.textContent = text;
  said.replaceChildren(note);
}
document.getElementById("sign-in").addEventListener("submit", async (event) => {
  event.preventDefault();
  go.disabled = true;
  said.replaceChildren();
  try {
    const response = await fetch("/api/sign-in", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ key: key.value }) });
    if (response.ok) return void location.reload();
    say((await response.json().catch(() => ({}))).error || `${response.status} from the server`);
  } catch {
    say("The server could not be reached");
  }
  go.disabled = false;
  key.select();
});
