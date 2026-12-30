// Runs in a page on messages.google.com, as the body of an async function with `email` and
// `requestKey` as arguments. Asks Google's attestation service (Waa) for a challenge, runs
// Google's own interpreter on it, and returns the resulting token as a JSON string.
const hex = (buf) => [...new Uint8Array(buf)].map((b) => b.toString(16).padStart(2, "0")).join("");
const sha256 = async (s) => hex(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(s)));

const reply = await fetch("https://waa-pa.googleapis.com/$rpc/google.internal.waa.v1.Waa/Create", {
  method: "POST",
  headers: {
    "content-type": "application/json+protobuf",
    "x-goog-api-key": "AIzaSyBGb5fGAyC-pRcRU6MUHb__b_vKha71HRE", // the web client's public key
    "x-user-agent": "grpc-web-javascript/0.1",
  },
  body: JSON.stringify([requestKey]),
});
if (!reply.ok) throw new Error(`Waa/Create: HTTP ${reply.status}`);
const [plain, scrambled] = await reply.json();
// The challenge comes either as is, or base64 with every byte shifted down by 97.
let challenge = plain;
if (!challenge && scrambled) {
  const bytes = Uint8Array.from(atob(scrambled), (c) => c.charCodeAt(0) + 97);
  challenge = JSON.parse(new TextDecoder().decode(bytes));
}
const [, , script, , program, vmName] = challenge ?? [];
if (!script?.[3] || !program || !vmName) throw new Error("Waa/Create: unexpected challenge format");

if (!window[vmName]) {
  let url = new URL(script[3], "https://www.google.com").href;
  if (window.trustedTypes) url = trustedTypes.createPolicy("bubo", { createScriptURL: (u) => u }).createScriptURL(url);
  await new Promise((ok, fail) => {
    const el = document.createElement("script");
    el.onload = ok;
    el.onerror = () => fail(new Error("could not load the BotGuard interpreter"));
    el.src = url;
    document.documentElement.append(el);
  });
}
const nop = () => {};
const snapshot = await new Promise((ok) => window[vmName].a(program, ok, true, undefined, nop, [[], []], undefined, false, [nop, nop, nop, nop]));

// The token is bound to the account, which Google only sees salted and hashed here.
const salt = crypto.randomUUID().toUpperCase();
const binding = { selfId: await sha256(email + salt), salt: await sha256(salt) };
const token = await new Promise((ok) => snapshot(ok, [binding]));
if (!token) throw new Error("BotGuard returned no token");
return JSON.stringify({ token, salt, userAgent: navigator.userAgent });
