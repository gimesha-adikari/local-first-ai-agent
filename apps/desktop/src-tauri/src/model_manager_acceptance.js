// Opt-in test against the packaged WebView and an isolated encrypted profile.
void (async () => {
  const { invoke } = window.__TAURI_INTERNALS__;
  const result = { pass: false, steps: [] };
  const assert = (condition, message) => { if (!condition) throw new Error(message); };
  const waitFor = async (find, message) => {
    const end = performance.now() + 6000;
    while (performance.now() < end) {
      const match = find();
      if (match) return match;
      await new Promise((resolve) => setTimeout(resolve, 40));
    }
    throw new Error(message);
  };
  const button = (text) => [...document.querySelectorAll("button")].find(
    (item) => item.getClientRects().length && (item.textContent.trim() === text || item.getAttribute("aria-label") === text),
  );
  const click = async (text) => (await waitFor(() => button(text), `Missing button ${text}`)).click();
  const key = "lfm2.5-1.2b-instruct-q4_k_m";
  try {
    await click("Models");
    await waitFor(() => document.querySelectorAll(".catalog-card").length === 6, "The six catalog cards did not render");
    const vision = [...document.querySelectorAll(".catalog-card")].find((card) => card.textContent.includes("Screen vision"));
    assert(vision?.querySelector("h4").textContent === "LFM2.5-VL 1.6B (Q4_K_M)", "The screen vision pair is not one card");
    for (const text of ["1.2 GiB · LFM Open License v1.0", "US$10 million", "LFM2.5-VL-1.6B-Q4_K_M.gguf", "mmproj-LFM2.5-VL-1.6b-Q8_0.gguf",
      "aefc3c97c9eb30d9c0dd6af4c38250f5f5106b57c8cf92de7914c7d0a9c94da2", "2ce89e610c56f3198ece2b86cf61743a08b9307279c89125eb2412ebb908689d"]) {
      assert(vision.textContent.includes(text), `The screen vision card lacks ${text}`);
    }
    assert(button("Download LFM2.5-VL 1.6B (Q4_K_M)") && !button("Download LFM2.5-VL 1.6B (Q4_K_M)").disabled,
      "Screen vision cannot be downloaded");
    assert(button("Download Qwen3.5 4B (UD-Q4_K_XL)") && !button("Download Qwen3.5 4B (UD-Q4_K_XL)").disabled,
      "An available catalog entry cannot be downloaded");
    const unknown = await invoke("start_model_download", { key: "https://example.com/model", restart: false }).catch((error) => error);
    assert(unknown?.code === "not_found", "The command accepted an arbitrary model URL");
    result.steps.push("Six catalog cards, one two-file screen vision item, curated-only command");

    await click("Downloads");
    await waitFor(() => document.querySelector("progress")?.value === 32, "Interrupted model progress missing");
    assert(button("Retry") && !button("Retry").disabled, "Interrupted download cannot be retried");
    await click("Discard partial…");
    await click("Discard partial");
    await waitFor(() => document.body.textContent.includes("No downloads in progress"), "Partial download was not cleared");
    const state = await invoke("model_catalog");
    assert(state.entries.find((entry) => entry.artifact.key === key)?.status === "available", "Discard did not update the engine");
    result.steps.push("Interrupted download progress and confirmed discard");

    await click("Installed");
    await waitFor(() => document.body.textContent.includes("No model loaded"), "Installed library did not render");
    (await waitFor(() => document.querySelector(".model-import summary"), "Manual import missing")).click();
    assert(!button("Import Chat GGUF…")?.disabled && !!button("Import Chat GGUF…"), "Manual Chat path unavailable");
    assert(!button("Import BGE GGUF…")?.disabled && !!button("Import BGE GGUF…"), "Manual BGE path unavailable");
    assert((await invoke("bootstrap")).activeModelId === null, "The catalog loaded a model");
    result.steps.push("Installed and both native import entry points with an empty local runtime");

    await click("About & Licenses");
    await waitFor(() => document.querySelector('[aria-label="Screen vision model license"]')?.textContent.includes("US$10 million"),
      "The screen vision license is missing");
    result.steps.push("Screen vision license in About & Licenses");
    result.pass = true;
  } catch (error) {
    result.error = error?.message || String(error);
  } finally {
    document.documentElement.dataset.modelManagerResult = JSON.stringify(result);
  }
})();
