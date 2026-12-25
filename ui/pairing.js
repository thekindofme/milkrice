// Pairing an iPhone from Settings › iPhone sync: the QR code, the matching 6-digit code and
// the confirm step, which ends when the code expires. Loaded before app.js; uses its globals
// (S, $, invoke, esc, toast, fail, loadSync) only when called.
async function startPairing() {
  const box = $("#syncBox");
  let inv;
  try { inv = await invoke("sync_pair_start"); } catch (e) { fail(e); return; }
  // The desktop app refuses to grant once the code expires, so the confirm step must end then too.
  const deadline = Date.now() + (inv.expires_in_ms ?? 10 * 60 * 1000);
  S.pairing = true;
  const stop = async (cancel) => {
    clearInterval(S.pairTimer); S.pairTimer = null; S.pairing = false;
    if (cancel) await invoke("sync_pair_cancel").catch(() => {});
    loadSync();
  };
  box.innerHTML = `<div class="pair">
      <div class="pair-qr">${inv.svg}</div>
      <div class="pair-text"><b>Scan this with your iPhone</b>
        <ol class="steps-mini"><li>Open Milkrice on your iPhone.</li><li>Settings › Sync with Mac › <b>Pair with my Mac</b>.</li><li>Point the camera at this code.</li></ol>
        <p class="hint" id="pairState"><span class="spin"></span> Waiting for your iPhone…</p>
        <details class="pair-paste"><summary class="hint">No camera? Paste a code instead</summary><code>${esc(inv.qr)}</code> <button class="btn small" id="pairCopy">Copy</button></details>
        <button class="link" id="pairCancel">Cancel</button></div></div>`;
  $("#pairCancel").onclick = () => stop(true);
  $("#pairCopy").onclick = () => navigator.clipboard.writeText(inv.qr).then(() => toast("Copied"));
  S.pairTimer = setInterval(async () => {
    if (!$("#syncBox")) { stop(true); return; }
    if (Date.now() >= deadline) { toast("Pairing timed out. Try again."); stop(true); return; }
    let j;
    try { j = await invoke("sync_pair_poll"); } catch (e) { fail(e); stop(true); return; }
    if (!j) return;
    clearInterval(S.pairTimer); S.pairTimer = null;
    const t = $(".pair-text");
    t.innerHTML = `<b>“${esc(j.name)}” wants to join</b>
      <p>Check that your iPhone shows the same code:</p>
      <p class="pair-code">${esc(j.code.slice(0, 3))} ${esc(j.code.slice(3))}</p>
      <div style="display:flex;gap:10px;align-items:center"><button class="btn small primary" id="pairYes">The codes match</button><button class="link" id="pairNo">They don't match</button></div>
      <p class="hint" id="pairLeft"></p>`;
    const left = () => {
      const s = Math.max(0, Math.ceil((deadline - Date.now()) / 1000));
      const el = $("#pairLeft");
      if (el) el.textContent = `Confirm within ${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
      return s;
    };
    left();
    S.pairTimer = setInterval(() => {
      if (!$("#pairLeft")) { stop(true); return; }
      if (left() > 0) return;
      clearInterval(S.pairTimer); S.pairTimer = null;
      invoke("sync_pair_cancel").catch(() => {});
      t.innerHTML = `<b>This code expired before it was confirmed</b>
        <p>Nothing was shared. Start again to show a new code.</p>
        <div style="display:flex;gap:10px;align-items:center"><button class="btn small primary" id="pairAgain">Start again</button><button class="link" id="pairClose">Close</button></div>`;
      $("#pairAgain").onclick = () => { S.pairing = false; startPairing(); };
      $("#pairClose").onclick = () => stop(false);
    }, 1000);
    $("#pairYes").onclick = async () => {
      clearInterval(S.pairTimer); S.pairTimer = null;
      try { const name = await invoke("sync_pair_accept"); toast(`Paired with ${name}`, 3500); } catch (e) { fail(e); }
      stop(false);
    };
    $("#pairNo").onclick = () => { toast("Not paired. Nothing was shared."); stop(true); };
  }, 1000);
}
