import { IS_FIREFOX } from "./api";
import { $, debounce } from "./dom";
import { DEFAULT_SETTINGS, parseFileTypes, parseSites, type Settings } from "./settings";
import { loadSettings, saveSettings } from "./storage";

const capture = $<HTMLInputElement>("capture");
const threshold = $<HTMLInputElement>("threshold");
const types = $<HTMLTextAreaElement>("types");
const sites = $<HTMLTextAreaElement>("sites");
const priv = $<HTMLInputElement>("private");
const saved = $("saved");

function render(s: Settings): void {
  capture.checked = s.captureEnabled;
  threshold.value = String(s.minSizeMB);
  types.value = s.fileTypes.join(" ");
  sites.value = s.neverSites.join("\n");
  priv.checked = s.capturePrivate;
}

async function save(patch: Partial<Settings>): Promise<void> {
  await saveSettings(patch);
  saved.textContent = "Saved";
  setTimeout(() => (saved.textContent = ""), 1500);
}

async function init(): Promise<void> {
  render(await loadSettings());
  if (IS_FIREFOX) {
    $("private-hint").textContent +=
      " Firefox also needs “Run in Private Windows” allowed for Haul in about:addons.";
  }
  capture.addEventListener("change", () => void save({ captureEnabled: capture.checked }));
  priv.addEventListener("change", () => void save({ capturePrivate: priv.checked }));
  threshold.addEventListener("input", debounce(() => {
    const v = Number(threshold.value);
    if (threshold.value !== "" && Number.isFinite(v) && v >= 0) void save({ minSizeMB: v });
  }, 400));
  const saveTypes = () => save({ fileTypes: parseFileTypes(types.value) });
  const saveSites = () => save({ neverSites: parseSites(sites.value) });
  types.addEventListener("input", debounce(() => void saveTypes(), 600));
  sites.addEventListener("input", debounce(() => void saveSites(), 600));
  // Save now and show the normalised form once the user leaves the field.
  types.addEventListener("blur", async () => { await saveTypes(); render(await loadSettings()); });
  sites.addEventListener("blur", async () => { await saveSites(); render(await loadSettings()); });
  $("reset-types").addEventListener("click", async () => {
    await save({ fileTypes: [...DEFAULT_SETTINGS.fileTypes] });
    render(await loadSettings());
  });
}

void init();
