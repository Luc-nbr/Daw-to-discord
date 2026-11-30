const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);

const ui = {
  token: $("token"),
  botForm: $("bot-form"),
  botBtn: $("bot-btn"),
  botStatus: $("bot-status"),
  botHint: $("bot-hint"),
  inviteRow: $("invite-row"),
  inviteLink: $("invite-link"),
  device: $("device"),
  channels: $("channels"),
  channelField: $("channel-field"),
  refreshDevices: $("refresh-devices"),
  deviceHint: $("device-hint"),
  sourceStatus: $("source-status"),
  meterFill: $("meter-fill"),
  meterPeak: $("meter-peak"),
  guild: $("guild"),
  channel: $("channel"),
  joinBtn: $("join-btn"),
  volume: $("volume"),
  volumeOut: $("volume-out"),
  bitrate: $("bitrate"),
  buffer: $("buffer"),
  stats: $("stats"),
  live: $("live-badge"),
  toast: $("toast"),
};

const state = {
  settings: null,
  bot: null,
  capture: null,
  call: null,
  devices: [],
  guilds: [],
};

// ---------------------------------------------------------------- helpers

let toastTimer;
function toast(message, kind = "error") {
  ui.toast.textContent = message;
  ui.toast.className = `toast ${kind === "info" ? "info" : ""}`;
  ui.toast.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => (ui.toast.hidden = true), 6000);
}

async function call(cmd, args) {
  try {
    return await invoke(cmd, args);
  } catch (e) {
    toast(String(e));
    throw e;
  }
}

function option(value, label, selected = false) {
  const o = document.createElement("option");
  o.value = value;
  o.textContent = label;
  o.selected = selected;
  return o;
}

function setPill(text, kind = "") {
  ui.botStatus.textContent = text;
  ui.botStatus.className = `pill ${kind}`;
}

// ---------------------------------------------------------------- bot

function renderBot() {
  if (state.bot) {
    setPill(`Verbonden als ${state.bot.name}`, "ok");
    ui.botBtn.textContent = "Ontkoppelen";
    ui.token.disabled = true;
    ui.inviteRow.hidden = false;
    ui.botHint.hidden = true;
  } else {
    setPill("Niet verbonden");
    ui.botBtn.textContent = "Verbinden";
    ui.token.disabled = false;
    ui.inviteRow.hidden = true;
    ui.botHint.hidden = false;
  }
  ui.botBtn.disabled = false;
}

async function connectBot() {
  const token = ui.token.value.trim();
  if (!token) {
    toast("Vul eerst het token van je bot in.");
    return;
  }
  ui.botBtn.disabled = true;
  setPill("Verbinden…", "busy");
  try {
    state.bot = await call("connect_bot", { token });
    await loadGuilds();
  } catch {
    state.bot = null;
  }
  renderBot();
  renderCall();
}

ui.botForm.addEventListener("submit", async (e) => {
  e.preventDefault();
  if (state.bot) {
    ui.botBtn.disabled = true;
    await call("disconnect_bot").catch(() => {});
    state.bot = null;
    state.call = null;
    state.guilds = [];
    renderBot();
    renderGuilds();
    renderCall();
  } else {
    await connectBot();
  }
});

ui.inviteLink.addEventListener("click", (e) => {
  e.preventDefault();
  if (state.bot) call("open_link", { url: state.bot.invite_url });
});

document.querySelectorAll("[data-link]").forEach((a) =>
  a.addEventListener("click", (e) => {
    e.preventDefault();
    call("open_link", { url: a.dataset.link });
  }),
);

// ---------------------------------------------------------------- audio

function deviceLabel(d) {
  if (d.kind === "plugin") return d.name;
  const extra = `${d.channels} ch, ${Math.round(d.sample_rate / 100) / 10} kHz`;
  return `${d.name}${d.is_default ? " (standaard)" : ""} — ${extra}`;
}

async function loadDevices() {
  try {
    state.devices = await call("list_devices");
  } catch {
    state.devices = [];
  }
  renderDevices();
}

function renderDevices() {
  const selected = state.settings?.device_id;
  ui.device.replaceChildren(option("", "— kies een audiobron —", !selected));

  const groups = [
    ["plugin", "DAW-plugin (aanbevolen)"],
    ["input", "Ingangen"],
    ["loopback", "Systeemaudio (wat je hoort)"],
  ];
  for (const [kind, label] of groups) {
    const devices = state.devices.filter((d) => d.kind === kind);
    if (!devices.length) continue;
    const group = document.createElement("optgroup");
    group.label = label;
    for (const d of devices) group.append(option(d.id, deviceLabel(d), d.id === selected));
    ui.device.append(group);
  }
  if (selected && !state.devices.some((d) => d.id === selected)) {
    ui.device.append(option(selected, "(niet gevonden — aangesloten?)", true));
  }
  renderChannels();
}

function renderChannels() {
  const dev = state.devices.find((d) => d.id === ui.device.value);
  const count = dev?.channels ?? 0;
  ui.channelField.hidden = count <= 2;
  const first = state.settings?.first_channel ?? 1;
  ui.channels.replaceChildren();
  for (let c = 1; c + 1 <= count; c += 2) {
    ui.channels.append(option(String(c), `${c} + ${c + 1}`, c === first));
  }
}

async function selectDevice() {
  const deviceId = ui.device.value;
  if (!deviceId) return;
  const firstChannel = ui.channelField.hidden ? 1 : Number(ui.channels.value || 1);
  renderSourceStatus(null);
  try {
    state.capture = await call("select_device", { deviceId, firstChannel });
    state.settings.device_id = deviceId;
    state.settings.first_channel = firstChannel;
  } catch {
    state.capture = null;
  }
  renderCall();
}

ui.device.addEventListener("change", () => {
  renderChannels();
  selectDevice();
});
ui.channels.addEventListener("change", selectDevice);
ui.refreshDevices.addEventListener("click", loadDevices);

// Niveaumeter: -60 dB … 0 dB
let peakHold = 0;
let peakHoldAt = 0;
function dbPercent(peak) {
  if (peak <= 0.000001) return 0;
  const db = 20 * Math.log10(peak);
  return Math.max(0, Math.min(100, ((db + 60) / 60) * 100));
}

function renderSourceStatus(source) {
  ui.sourceStatus.hidden = !source;
  if (!source) return;
  const active = source === "plugin-active";
  ui.sourceStatus.className = `source-status ${active ? "ok" : "waiting"}`;
  ui.sourceStatus.textContent = active
    ? "Plugin actief: de masterfeed komt binnen."
    : "Wacht op de plugin… Zet ‘DAW to Discord’ als laatste effect op je masterbus en speel iets af.";
}

let lastMeter = null;
function onMeter(m) {
  lastMeter = m;
  renderSourceStatus(m.source);
  const pct = dbPercent(m.peak);
  ui.meterFill.style.setProperty("--level", `${pct}%`);
  const now = performance.now();
  if (pct >= peakHold || now - peakHoldAt > 1200) {
    peakHold = pct;
    peakHoldAt = now;
  }
  ui.meterPeak.style.left = `calc(${peakHold}% - 2px)`;
  renderStats();
}

function renderStats() {
  if (!state.call || !lastMeter) {
    ui.stats.textContent = state.capture
      ? `Bron: ${state.capture.device_name} · ${state.capture.sample_rate / 1000} kHz`
      : "";
    return;
  }
  const m = lastMeter;
  ui.stats.textContent =
    `${state.call.bitrate_kbps} kbps · buffer ${m.buffered_ms} ms · ` +
    `haperingen ${m.underruns} · overlopen ${m.overruns}`;
}

// ---------------------------------------------------------------- kanalen

async function loadGuilds() {
  if (!state.bot) {
    state.guilds = [];
  } else {
    state.guilds = await call("list_guilds").catch(() => []);
  }
  renderGuilds();
}

function renderGuilds() {
  const wantGuild = ui.guild.value || state.call?.guild_id || state.settings?.guild_id;
  ui.guild.replaceChildren();
  if (!state.guilds.length) {
    ui.guild.append(option("", state.bot ? "Bot zit nog in geen enkele server" : "Verbind eerst de bot"));
  }
  for (const g of state.guilds) ui.guild.append(option(g.id, g.name, g.id === wantGuild));
  ui.guild.disabled = !state.guilds.length || !!state.call;
  renderVoiceChannels();
}

function renderVoiceChannels() {
  const guild = state.guilds.find((g) => g.id === ui.guild.value);
  const want = ui.channel.value || state.call?.channel_id || state.settings?.channel_id;
  ui.channel.replaceChildren();
  if (guild && !guild.channels.length) ui.channel.append(option("", "Geen voicekanalen zichtbaar"));
  for (const c of guild?.channels ?? []) {
    const who = c.members ? ` · ${c.members} aanwezig` : "";
    ui.channel.append(option(c.id, `🔊 ${c.name} (${c.bitrate_kbps} kbps)${who}`, c.id === want));
  }
  ui.channel.disabled = !guild?.channels.length || !!state.call;
  renderCall();
}

ui.guild.addEventListener("change", () => {
  ui.channel.value = "";
  renderVoiceChannels();
});

function renderCall() {
  const streaming = !!state.call;
  ui.live.hidden = !streaming;
  ui.joinBtn.textContent = streaming ? "Stop streamen" : "Start streamen";
  ui.joinBtn.classList.toggle("stop", streaming);
  ui.joinBtn.disabled = !streaming && !(state.bot && state.capture && ui.channel.value);
  ui.guild.disabled = streaming || !state.guilds.length;
  ui.channel.disabled = streaming || !ui.channel.options.length || !ui.channel.value;
  renderStats();
}

ui.joinBtn.addEventListener("click", async () => {
  ui.joinBtn.disabled = true;
  if (state.call) {
    await call("leave_channel").catch(() => {});
    state.call = null;
  } else {
    try {
      state.call = await call("join_channel", {
        guildId: ui.guild.value,
        channelId: ui.channel.value,
      });
      const wanted = Number(ui.bitrate.value);
      if (state.call.bitrate_kbps < wanted) {
        toast(
          `Dit kanaal staat op ${state.call.bitrate_kbps} kbps. Verhoog de bitrate van het kanaal in Discord voor betere kwaliteit.`,
          "info",
        );
      }
    } catch {
      state.call = null;
    }
  }
  renderGuilds();
});

// ---------------------------------------------------------------- instellingen

ui.volume.addEventListener("input", () => {
  ui.volumeOut.textContent = `${ui.volume.value}%`;
  call("set_volume", { volume: Number(ui.volume.value) / 100 });
});

ui.bitrate.addEventListener("change", async () => {
  const info = await call("set_bitrate", { kbps: Number(ui.bitrate.value) }).catch(() => null);
  if (info) state.call = info;
  renderStats();
});

ui.buffer.addEventListener("change", () => call("set_buffer", { bufferMs: Number(ui.buffer.value) }));

function selectValue(select, value) {
  const v = String(value);
  if (![...select.options].some((o) => o.value === v)) select.append(option(v, v));
  select.value = v;
}

// ---------------------------------------------------------------- events

listen("meter", (e) => onMeter(e.payload));

let guildRefresh;
listen("app-event", ({ payload }) => {
  switch (payload.kind) {
    case "guilds-changed":
      clearTimeout(guildRefresh);
      guildRefresh = setTimeout(loadGuilds, 250);
      break;
    case "call-ended":
      state.call = null;
      toast(payload.message ?? "Gestopt met streamen.", "info");
      renderGuilds();
      break;
    case "bot-disconnected":
      state.bot = null;
      state.call = null;
      state.guilds = [];
      toast(payload.message ?? "Verbinding met Discord verbroken.");
      renderBot();
      renderGuilds();
      break;
    case "audio-error":
      toast(`Audiofout: ${payload.message}`);
      break;
  }
});

// ---------------------------------------------------------------- start

async function init() {
  const snap = await invoke("get_state");
  state.settings = snap.settings;
  state.bot = snap.bot;
  state.capture = snap.capture;
  state.call = snap.call;

  ui.token.value = snap.settings.token ?? "";
  ui.volume.value = Math.round((snap.settings.volume ?? 1) * 100);
  ui.volumeOut.textContent = `${ui.volume.value}%`;
  selectValue(ui.bitrate, snap.settings.bitrate_kbps);
  selectValue(ui.buffer, snap.settings.buffer_ms);

  renderBot();
  await loadDevices();

  // Vorige audiobron automatisch weer openen.
  if (!state.capture && ui.device.value && state.devices.some((d) => d.id === ui.device.value)) {
    await selectDevice();
  }

  if (state.bot) {
    await loadGuilds();
  } else if (ui.token.value) {
    await connectBot();
  } else {
    renderGuilds();
  }
}

init().catch((e) => toast(String(e)));
