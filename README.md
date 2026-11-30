# DAW to Discord

Zet de masterfeed van je DAW live en in stereo in een Discord-voicekanaal.

Het bestaat uit twee delen:

- **De VST3-plugin _DAW to Discord_** zet je als laatste effect op je masterbus. Hij
  verandert niets aan je geluid en voegt **0 samples latency** toe. Een kopie van de
  masterfeed gaat via gedeeld geheugen naar de app.
- **De app** (Tauri 2 + Rust) stuurt die feed via je eigen Discord-bot naar een
  voicekanaal.

```
DAW ─► masterbus ─► [DAW to Discord-plugin] ─► je speakers   (ongewijzigd, 0 latency)
                              │
                              └─ gedeeld geheugen ─► app ─► bot ─► voicekanaal
```

Waarom een bot en niet gewoon je microfoon? Discord haalt je microfoon door
ruisonderdrukking, echo-onderdrukking en automatische volumeregeling. Voor spraak is
dat handig, maar muziek gaat er kapot van. Een bot stuurt het signaal ongefilterd en
in stereo door, met de bitrate die het kanaal toestaat.

## Over latency

- **In je DAW: 0 samples.** De plugin meldt 0 latency aan de host en geeft de audio
  bit-voor-bit ongewijzigd door, dus je DAW hoeft niets te compenseren. Hij wacht ook
  nooit op de app: loopt de app achter, dan overschrijft de plugin gewoon oude audio.
  Je DAW kan er dus nooit door haperen.
- **Naar Discord:** zoals bij elke stream over internet zit er vertraging tussen jou en
  je luisteraars. De app voegt daar zelf alleen een kleine buffer aan toe (standaard
  60 ms, in te stellen) om haperingen te voorkomen.

## 1. Een Discord-bot maken (eenmalig)

1. Ga naar het [Discord Developer Portal](https://discord.com/developers/applications)
   en klik op **New Application**. Geef hem een naam, bijvoorbeeld "DAW".
2. Open links **Bot** en klik op **Reset Token**. Kopieer het token.
   Deel het met niemand: met het token kan iedereen je bot besturen.
3. Je hebt geen "Privileged Gateway Intents" nodig.
4. Start de app, plak het token en klik op **Verbinden**.
5. Klik op **Nodig hem uit** en kies je server. De bot vraagt alleen de rechten
   *Kanaal bekijken*, *Verbinden* en *Spreken*.

## 2. De plugin installeren

Kopieer de map `DAW to Discord.vst3` naar de VST3-map van je systeem:

| Systeem | Map |
| --- | --- |
| Windows | `C:\Program Files\Common Files\VST3\` |
| macOS | `~/Library/Audio/Plug-Ins/VST3/` |
| Linux | `~/.vst3/` |

Laat je DAW opnieuw naar plugins zoeken en zet **DAW to Discord** als **laatste**
effect op je masterbus, dus na je limiter. Zo hoort Discord precies wat jij hoort.

Op macOS is de plugin niet ondertekend. Heb je hem gedownload, haal dan eerst de
quarantaine-markering weg:

```bash
xattr -dr com.apple.quarantine ~/Library/Audio/Plug-Ins/VST3/DAW\ to\ Discord.vst3
```

De plugin heeft één parameter, **Doorsturen** (aan/uit). Staat hij uit, dan stuurt hij
niets naar de app. Het geluid in je DAW blijft altijd hetzelfde.

Staat de plugin in meerdere projecten of op meerdere sporen tegelijk? Dan stuurt
alleen de eerste die speelt door. Een andere instantie neemt pas over als die eerste
een seconde stil is.

## 3. Streamen

1. Kies in de app bij **Audiobron** de optie **Masterfeed van de VST3-plugin**. Dat is
   ook de standaard. Speel iets af in je DAW: de status springt op *Plugin actief*
   en de niveaumeter beweegt.
2. Kies een **server** en een **voicekanaal** en klik op **Start streamen**.

Verander je in je DAW de samplerate, dan schakelt de app automatisch mee.

Tips voor de beste kwaliteit:

- Zet de **bitrate van het voicekanaal** in Discord omhoog. Zonder Server Boost kan
  dat tot 96 kbps, met boosts tot 384 kbps. De app gebruikt nooit meer dan het kanaal
  toestaat en meldt het als het kanaal lager staat dan jouw instelling.
- Hoor je haperingen? Zet de **buffer** op 100 of 200 ms. Dat geeft iets meer
  vertraging maar is stabieler. Het aantal haperingen staat onderaan in de app.
- Laat je master niet clippen. Discord kan niet harder dan 0 dBFS.

### Zonder plugin

De app kan ook een gewone audio-ingang opnemen, bijvoorbeeld een virtuele kabel
(VB-Cable, BlackHole) of de loopback-kanalen van je audio-interface. Op Windows kun je
ook een uitgang opnemen onder *Systeemaudio (wat je hoort)*.

### Waar staat wat?

De plugin en de app delen een bestand van ongeveer 1 MB in de tijdelijke map van je
gebruiker: `daw-to-discord-feed-v1.bin`. Wil je een andere plek, zet dan voor zowel de
DAW als de app de omgevingsvariabele `DAW_TO_DISCORD_FEED` op hetzelfde pad.

De instellingen van de app, inclusief het bot-token, staan onversleuteld in
`settings.json`:

- Windows: `%APPDATA%\com.dawtodiscord.app\`
- macOS: `~/Library/Application Support/com.dawtodiscord.app/`
- Linux: `~/.config/com.dawtodiscord.app/`

## Downloaden via GitHub

Open het tabblad **Actions**, kies **Build** en klik op **Run workflow**. Na afloop staan
de plugin (`.vst3`) en de app-installer voor Windows, macOS en Linux onder *Artifacts*.
De builds zijn niet ondertekend, dus Windows SmartScreen en macOS Gatekeeper geven de
eerste keer een waarschuwing.

## Zelf bouwen

Benodigd:

- [Rust](https://rustup.rs/) (stable)
- [Node.js](https://nodejs.org/) 18 of nieuwer (alleen voor de Tauri-CLI)
- [CMake](https://cmake.org/download/), omdat libopus statisch wordt meegebouwd
- De [Tauri-voorwaarden](https://v2.tauri.app/start/prerequisites/) voor je OS.
  Op Windows: de *Microsoft C++ Build Tools* en WebView2 (zit al in Windows 11).
  Op Linux heb je daarnaast `libasound2-dev` nodig.

De plugin bouwen (komt in `target/bundled/DAW to Discord.vst3`):

```bash
cargo xtask bundle daw_to_discord_plugin --release
```

De app starten in ontwikkelmodus:

```bash
npm install
```

```bash
npm run dev
```

Een installer voor de app maken (komt in `target/release/bundle/`):

```bash
npm run build
```

Tests:

```bash
cargo test --workspace
```

Wat er getest is:

- de plugin slaagt voor alle 537 tests van Steinbergs officiële VST3-validator;
- in een VST3-testhost: latency 0, uitvoer bit-voor-bit gelijk aan de invoer, en de
  feed bevat exact dezelfde samples;
- `process()` alloceert nooit geheugen. Controleer dat zelf door een debug-build met
  `--features assert_process_allocs` te bundelen: nih-plug breekt dan af bij elke
  allocatie in de audiothread.

## Projectindeling

```
plugin/              de VST3-plugin (nih-plug)
crates/daw-feed/     lock-vrije ringbuffer in gedeeld geheugen (plugin ↔ app)
src-tauri/src/
  audio.rs           bronnen (plugin-feed, ingangen, loopback) en jitterbuffer
  discord.rs         bot, servers/kanalen, voice-verbinding (met DAVE-encryptie)
  lib.rs             Tauri-commando's, instellingen, niveaumeter
src/                 frontend van de app (HTML/CSS/JS, geen bundler nodig)
xtask/               bundelt de plugin (`cargo xtask bundle`)
```

## Licentie

De VST3-bindings die nih-plug gebruikt (`vst3-sys`) vallen onder GPLv3. Daarom heeft de
plugin ook een GPLv3-licentie.
