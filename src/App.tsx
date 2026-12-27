import { tr, localizeMessage, LANGUAGES, setLanguage } from "./i18n";
import { shownName } from "./entryName";
import { useLanguage } from "./useLanguage";
import { useState, useCallback, useRef, useEffect } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { openUrl } from "@tauri-apps/plugin-opener";
import { check as checkForUpdate } from "@tauri-apps/plugin-updater";
import type { Update } from "@tauri-apps/plugin-updater";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { getVersion } from "@tauri-apps/api/app";

const DONATION_URL = "https://www.paypal.com/donate/?business=6HJ3B9NAZZRV2&currency_code=USD&no_recurring=1";

const IS_SECTOR_VIEW_WINDOW = getCurrentWindow().label.startsWith("sv");

// The release workflow downloads this exact build for every target.
import redumperManifest from "../.redumper/upstream.json";
const REDUMPER_INTERNAL_VERSION = `redumper (build: ${redumperManifest.tag})`;
import { open, save, confirm } from "@tauri-apps/plugin-dialog";
import { SectorView } from "./SectorView";
import { DiscInfo } from "./DiscInfo";
import { EntryTools, EntryToolRequest } from "./EntryTools";
import { CreateSkeleton } from "./CreateSkeleton";
import { DumpView } from "./DumpView";
import { readAudioCdPreferences, saveAudioCdPreferences, useAudioCdTools } from "./AudioCdTools";
import { LaunchScreen } from "./LaunchScreen";
import { DumpSettings, readDumpOptions } from "./DumpSettings";
import type { AudioFormat } from "./DumpSettings";
import { useDiscDump } from "./dump";
import iconDark from "./assets/icon_dark.png";
import iconLight from "./assets/icon_light.png";
import "./App.css";

interface DiscEntry {
  name: string;
  is_dir: boolean;
  lba: number;
  size: number;
  size_bytes: number;
  modified: string;
  deleted?: boolean;
  // CD-ROM XA streaming file: offer the "as XA" extraction for it.
  is_xa?: boolean;
}

interface DateReport {
  pvd_created: string;
  pvd_modified: string;
  latest_path: string;
  latest_date: string;
  entries_scanned: number;
  latest_file_date: string;
  latest_file_path: string;
  latest_directory_date: string;
  latest_directory_path: string;
  absolute_latest_date: string;
  absolute_latest_sources: string[];
}

// Detection returns filesystems and alternative views of them in one list.
// Joliet and Rock Ridge are name views of the same ISO 9660 tree, Path Table is
// an index of it, and El Torito is a boot image rather than a tree — extracting
// the list verbatim would write the ISO files several times over under different
// names, and fail outright on the index.
//
// `name` is the folder to write into; `pass` is what save_directory wants, which
// for ISO 9660 is the namespace to read the names through.
const ISO_VIEWS = ["Joliet", "Rock Ridge", "Path Table", "El Torito"];

function distinctFilesystems(list: string[]): { name: string; pass: string }[] {
  const out: { name: string; pass: string }[] = [];
  // A UDF-bridge disc — most video and data DVDs — carries UDF and ISO 9660 as
  // two descriptions of the same files, with ISO 9660 present for compatibility.
  // Taking both would write the whole disc twice, so UDF stands for both.
  const udf = list.find((fs) => fs.startsWith("UDF"));
  if (udf) {
    out.push({ name: udf, pass: udf });
  } else if (list.includes("ISO 9660")) {
    // Richest naming wins: Rock Ridge keeps POSIX names, Joliet long Unicode ones.
    const pass = list.includes("Rock Ridge") ? "Rock Ridge"
      : list.includes("Joliet") ? "Joliet"
      : "ISO 9660";
    out.push({ name: "ISO 9660", pass });
  }
  // HFS alongside ISO 9660 is a Mac/PC hybrid and XDVDFS alongside it is an Xbox
  // game partition next to a DVD-Video zone — those really are separate content,
  // so unlike the views above they each get their own extraction.
  for (const fs of list) {
    if (fs === "ISO 9660" || fs.startsWith("UDF") || ISO_VIEWS.includes(fs)) continue;
    out.push({ name: fs, pass: fs });
  }
  return out;
}

// Inline SVG icons, replacing the pictographic emoji this UI used to draw.
//
// Those came from the host's colour-emoji font, and on Fedora 44 rendering one
// crashes WebKitGTK's Skia backend in its COLRv1 gradient path — so every file
// listing killed the renderer and left a white window (issue #11). Drawing them
// ourselves removes the dependency on whatever font the system happens to ship,
// and gets the same icons on all three platforms rather than three different
// sets. Sized in `em` so they inherit the font-size the emoji were sized by,
// and stroked in `currentColor` so they follow all four themes for free.
//
// Symbols that default to text presentation — ✕, ⚙, ⚠ — are left alone: they
// come from a normal text font and never reach the COLRv1 code.
type IconName =
  | "folder" | "folder-open" | "file" | "disc" | "disc-data" | "music" | "filesystem"
  | "calendar" | "refresh" | "search" | "volume" | "muted" | "repeat" | "download"
  | "file-image" | "file-video" | "file-audio" | "file-text" | "file-web"
  | "file-archive" | "file-exec" | "file-disc" | "file-font" | "export-list" | "warning" | "arrow-up" | "index" | "play" | "pause" | "eject";

const tile = (fill: string) => (
  <rect x="1.7" y="1.7" width="12.6" height="12.6" rx="3" fill={fill} />
);

const ICON_PATHS: Record<IconName, React.ReactNode> = {
  "folder-open": <path fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round"
    d="M2 12.5V4a1 1 0 0 1 1-1h3l1.5 2H12a1 1 0 0 1 1 1v1M2 12.5 4 7h10l-2 5.5H2Z" />,
  refresh: <path fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round"
    d="M13 6a5 5 0 1 0 .2 3.4M13 2.5V6H9.5" />,
  eject: <>
    <path fill="currentColor" d="M8.44 3.3a.6.6 0 0 0-.88 0L2.9 8.36a.6.6 0 0 0 .44 1h9.32a.6.6 0 0 0 .44-1Z" />
    <rect fill="currentColor" x="2.8" y="11" width="10.4" height="1.8" rx="0.6" />
  </>,
  folder: <>
    <path fill="#D2952F" d="M1.6 4.3a1 1 0 0 1 1-1h3.2l1.4 1.7h6.2a1 1 0 0 1 1 1v1.4H1.6Z" />
    <path fill="#EFB759" d="M1.6 6.2h12.8v6.1a1 1 0 0 1-1 1H2.6a1 1 0 0 1-1-1Z" />
  </>,
  // The unknown type is the tile itself with a corner turned down, rather than a
  // page drawn inside a tile — that read as a document sitting on a card and
  // meant nothing. Same square footprint as every other type, neutral grey so a
  // file we cannot place still looks different from the ones we can.
  file: <>
    <path fill="#7A8593" d="M4.7 1.7H9.8L14.3 6.2V11.3A3 3 0 0 1 11.3 14.3H4.7A3 3 0 0 1 1.7 11.3V4.7A3 3 0 0 1 4.7 1.7Z" />
    <path fill="#AEB8C4" d="M9.8 1.7 14.3 6.2H11a1.2 1.2 0 0 1-1.2-1.2Z" />
  </>,
  disc: <>
    <circle cx="8" cy="8" r="6.1" fill="#C3D0DF" />
    <path fill="#8FB9E8" d="M8 1.9a6.1 6.1 0 0 1 5.3 3.1l-2.1 1.2A3.7 3.7 0 0 0 8 4.3Z" />
    <circle cx="8" cy="8" r="1.9" fill="#4A5768" />
    <circle cx="8" cy="8" r="0.7" fill="#EDF1F6" />
  </>,
  "disc-data": <>
    <circle cx="8" cy="8" r="6.1" fill="#C3D0DF" />
    <path fill="#B39BE6" d="M8 1.9a6.1 6.1 0 0 1 5.3 3.1l-2.1 1.2A3.7 3.7 0 0 0 8 4.3Z" />
    <circle cx="8" cy="8" r="1.9" fill="#4A5768" />
    <circle cx="8" cy="8" r="0.7" fill="#EDF1F6" />
  </>,
  music: <>
    <path fill="#6AA9F0" d="M6.1 11.8V4.2l6.2-1.3v7.5h-1.5V4.6l-3.2.7v6.5Z" />
    <ellipse cx="4.7" cy="12" rx="1.9" ry="1.55" fill="#6AA9F0" />
    <ellipse cx="10.9" cy="10.7" rx="1.9" ry="1.55" fill="#6AA9F0" />
  </>,
  // Drawn rather than set as ▶ and ⏸: those are unrelated characters from
  // possibly different fonts, so their relative size is whatever the platform
  // decides — the pause read visibly smaller than the play beside it. Matched
  // here to the same 9-unit height and drawn in currentColor so the playing
  // row keeps its accent.
  play: <path fill="currentColor" d="M5.6 3.4 12.6 8l-7 4.6Z" />,
  pause: <>
    <rect x="5" y="3.5" width="2.3" height="9" rx="0.7" fill="currentColor" />
    <rect x="8.7" y="3.5" width="2.3" height="9" rx="0.7" fill="currentColor" />
  </>,
  // The Path Table is metadata about ISO 9660, not a filesystem beside it — a
  // list rather than the stack of layers the real ones carry.
  index: <>
    <circle cx="3.3" cy="4.2" r="1.1" fill="#8AB4F8" />
    <circle cx="3.3" cy="8" r="1.1" fill="#8AB4F8" />
    <circle cx="3.3" cy="11.8" r="1.1" fill="#8AB4F8" />
    <path fill="none" stroke="#5B8DEF" strokeWidth="1.5" strokeLinecap="round" d="M6.5 4.2h6.2M6.5 8h6.2M6.5 11.8h4.1" />
  </>,
  filesystem: <>
    <path fill="#8AB4F8" d="M8 2.1 14.4 5.2 8 8.3 1.6 5.2Z" />
    <path fill="#5B8DEF" d="m3 7.5-1.4.7L8 11.3l6.4-3.1-1.4-.7L8 10Z" />
    <path fill="#3E6FD0" d="m3 10.3-1.4.7L8 14.1l6.4-3.1-1.4-.7L8 12.8Z" />
  </>,
  // Kept as a plain outline in currentColor: it sits on a coloured toolbar
  // button, so it takes that button's own text colour and stays legible on
  // every theme rather than fighting the background with fixed fills.
  // Drawn to an exactly square 11.6 x 11.6 extent, centred in the box, so it
  // matches the other toolbar glyphs rather than being fractionally taller.
  calendar: <>
    <rect x="2.2" y="4.2" width="11.6" height="9.6" rx="1.1" fill="none" stroke="currentColor" strokeWidth="1.5" />
    <path fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" d="M2.2 7.4h11.6M5.6 2.2v3.4M10.4 2.2v3.4" />
  </>,
  "arrow-up": <>
    <path fill="none" stroke="currentColor" strokeWidth="1.9" strokeLinecap="round" strokeLinejoin="round" d="M8 13.4V2.9M3.4 7.5 8 2.9l4.6 4.6" />
  </>,
  search: <>
    <circle cx="6.8" cy="6.8" r="4.8" fill="none" stroke="currentColor" strokeWidth="1.9" />
    <path fill="none" stroke="currentColor" strokeWidth="2.2" strokeLinecap="round" d="m10.5 10.5 3.6 3.6" />
  </>,
  volume: <>
    <path fill="#C3D0DF" d="M3.1 6.1h2.3l3.3-2.9v9.6L5.4 9.9H3.1Z" />
    <path fill="none" stroke="#6AA9F0" strokeWidth="1.4" strokeLinecap="round" d="M11 5.9a3 3 0 0 1 0 4.2M12.9 4.1a5.6 5.6 0 0 1 0 7.8" />
  </>,
  muted: <>
    <path fill="#C3D0DF" d="M3.1 6.1h2.3l3.3-2.9v9.6L5.4 9.9H3.1Z" />
    <path fill="none" stroke="#DE5A53" strokeWidth="1.6" strokeLinecap="round" d="m11.1 6.3 3.3 3.4M14.4 6.3l-3.3 3.4" />
  </>,
  repeat: <>
    <path fill="none" stroke="#6AA9F0" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" d="M3 6.7V6a1.9 1.9 0 0 1 1.9-1.9h6.4M13 9.3V10a1.9 1.9 0 0 1-1.9 1.9H4.7" />
    <path fill="#6AA9F0" d="m10.4 1.8 3 2.3-3 2.3ZM5.6 14.2l-3-2.3 3-2.3Z" />
  </>,
  download: <>
    <path fill="#6AA9F0" d="M7.1 2.2h1.8v4.9h2.5L8 11.2 4.6 7.1h2.5Z" />
    <rect x="2.8" y="12.3" width="10.4" height="1.7" rx="0.85" fill="#93A3B6" />
  </>,
  // A known type fills the whole box: a rounded tile in its colour with a white
  // symbol knocked out. The document silhouette these started as is tall and
  // narrow, so whatever mark went inside it only got a few pixels and turned to
  // mush at 14px. Unknown files keep the plain page above, which usefully makes
  // "I do not know what this is" look different from every type we do know.
  "file-image": <>{tile("#3E9E6B")}
    <circle cx="6" cy="6.2" r="1.35" fill="#fff" />
    <path fill="#fff" d="M3.5 11.8 6.3 8.3l1.9 2.2 1.5-1.7 2.8 3Z" />
  </>,
  "file-video": <>{tile("#C94F38")}
    <path fill="#fff" d="M6.2 4.9 11.4 8 6.2 11.1Z" />
  </>,
  "file-audio": <>{tile("#7B5AC6")}
    <path fill="#fff" d="M7.4 10.5V4.8l3.8-.85v1.9L8.9 6.4v4.1Z" />
    <ellipse cx="6.2" cy="10.7" rx="1.7" ry="1.4" fill="#fff" />
  </>,
  "file-text": <>{tile("#66768B")}
    <path stroke="#fff" strokeWidth="1.35" strokeLinecap="round" d="M4.6 5.7h6.8M4.6 8h6.8M4.6 10.3h4.4" />
  </>,
  "file-web": <>{tile("#2C6FC2")}
    <circle cx="8" cy="8" r="3.6" fill="none" stroke="#fff" strokeWidth="1.2" />
    <path fill="none" stroke="#fff" strokeWidth="1.2" d="M4.4 8h7.2M8 4.4c1.9 2.1 1.9 5.1 0 7.2-1.9-2.1-1.9-5.1 0-7.2Z" />
  </>,
  "file-archive": <>{tile("#BE8720")}
    <path fill="#fff" d="M7.2 3.3h1.6v1.6H7.2Zm0 3h1.6v1.6H7.2Z" />
    <rect x="6.5" y="8.9" width="3" height="3.6" rx="0.8" fill="#fff" />
    <rect x="7.45" y="10.1" width="1.1" height="1.3" rx="0.35" fill="#BE8720" />
  </>,
  "file-exec": <>{tile("#515F76")}
    <path fill="none" stroke="#fff" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" d="m4.7 5.5 2.4 2.5-2.4 2.5" />
    <path stroke="#fff" strokeWidth="1.5" strokeLinecap="round" d="M8.3 10.5h3" />
  </>,
  "file-disc": <>{tile("#2B8996")}
    <circle cx="8" cy="8" r="3.6" fill="#fff" />
    <circle cx="8" cy="8" r="1.15" fill="#2B8996" />
  </>,
  // The damaged-sector report. This was a "✕", which reads as close or dismiss
  // everywhere else in the interface — and being red made it look like a
  // destructive action rather than "there are unreadable sectors on this disc".
  warning: <>
    <path fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinejoin="round" d="M8 2.3 14.7 13.5H1.3Z" />
    <path fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" d="M8 6.5v3" />
    <circle cx="8" cy="11.7" r="0.85" fill="currentColor" />
  </>,
  // A list with an arrow leaving it. This was three plain horizontal rules,
  // which is the universal hamburger-menu glyph — it read as a menu or a
  // settings button rather than "write this listing out to a file".
  "export-list": <>
    <path fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" d="M2.2 3.6h7.2M2.2 8h7.2M2.2 12.4h4.6" />
    <path fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" d="M12.4 3.6v8.9M10.1 10.2l2.3 2.3 2.3-2.3" />
  </>,
  "file-font": <>{tile("#966334")}
    <path fill="#fff" d="M8 3.5 11.9 12.5H10.15l-.72-1.75H6.57l-.72 1.75H4.1Zm-.85 5.6h1.7L8 7Z" />
  </>,
};

// Which icon a filename gets. Extension-based, like the double-click behaviour
// that already keys off PREVIEW_EXTS and NESTED_IMAGE_EXTS. Deliberately not
// the host's registered-application icon: that needs separate Windows, macOS
// and Linux implementations, and Linux has no dependable answer — the same
// class of host dependency that caused the white window on Fedora.
const FILE_ICON_BY_EXT: Record<string, IconName> = {};
for (const [icon, exts] of [
  ["file-image", ["jpg", "jpeg", "png", "gif", "bmp", "tif", "tiff", "webp", "ico", "pcx", "tga", "svg", "heic", "psd", "pict", "pic"]],
  ["file-video", ["mp4", "m4v", "mov", "avi", "mkv", "webm", "mpg", "mpeg", "m2v", "wmv", "flv", "ogv", "3gp", "vob", "str", "rm", "asf"]],
  ["file-audio", ["mp3", "wav", "flac", "ogg", "aac", "m4a", "wma", "aif", "aiff", "au", "mid", "midi", "voc", "mod", "xm", "s3m", "it", "xa", "cda", "snd"]],
  ["file-web", ["html", "htm", "xml", "json", "css", "js", "shtml", "asp", "php"]],
  ["file-text", ["txt", "rtf", "md", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "epub", "csv", "log", "ini", "cfg", "nfo", "pdf", "diz", "me", "1st", "inf", "reg"]],
  ["file-archive", ["zip", "tar", "tgz", "tbz", "txz", "gz", "bz2", "xz", "7z", "rar", "cab", "lha", "lzh", "arj", "ace", "vpk", "pak", "wad", "z"]],
  ["file-exec", ["exe", "com", "bat", "cmd", "dll", "sh", "app", "msi", "scr", "drv", "sys", "ocx", "vxd", "386", "so", "dylib"]],
  ["file-disc", ["iso", "img", "chd", "cdi", "nrg", "mdx", "mds", "cue", "gdi", "ccd", "wbfs", "cso", "ciso", "zso", "ecm", "uif", "wux", "wud", "gcz", "wua", "rvz", "wia", "nds", "toc", "b5t", "b6t", "daa"]],
  ["file-font", ["ttf", "otf", "fon", "fnt", "pfb", "pfm", "ffil"]],
] as [IconName, string[]][]) {
  for (const e of exts) FILE_ICON_BY_EXT[e] = icon;
}

function fileIcon(name: string): IconName {
  const dot = name.lastIndexOf(".");
  if (dot < 0) return "file";
  // Disc filenames often carry a version suffix like "FOO.EXE;1".
  const ext = name.slice(dot + 1).toLowerCase().split(";")[0];
  return FILE_ICON_BY_EXT[ext] ?? "file";
}

// Icons drawn in currentColor rather than fixed colours: they inherit whatever
// they sit on, so the light-theme darkening below must leave them alone or it
// turns white glyphs grey against a coloured button.
const FOLLOWS_TEXT: IconName[] = ["folder-open", "refresh", "calendar", "search", "export-list", "warning", "arrow-up", "play", "pause", "eject"];

function Icon({ name, className }: { name: IconName; className?: string }) {
  const classes = [
    "dx-icon",
    ...(FOLLOWS_TEXT.includes(name) ? ["dx-icon--follows-text"] : []),
    ...(className ? [className] : []),
  ].join(" ");
  return (
    <svg
      className={classes}
      viewBox="0 0 16 16"
      width="1em"
      height="1em"
      aria-hidden="true"
      focusable="false"
    >
      {ICON_PATHS[name]}
    </svg>
  );
}

// The filesystem to open a disc into. Path Table is an index rather than a tree
// — it lists directories and serves nothing below the root — so it is never
// where a disc should land, even on the rare disc that detects it first.
function firstBrowsableFs(detected: string[]): string {
  return detected.find((f) => f !== "Path Table") ?? detected[0] ?? "";
}

// An earlier session that holds a volume of its own, apart from the one the
// disc opens into, is offered as a view named after its track:
// "ISO 9660 (Track 2)". The track it belongs to, or null for any other view.
function viewTrack(fs: string): number | null {
  const m = /^ISO 9660 \(Track (\d+)\)$/.exec(fs);
  return m ? Number(m[1]) : null;
}

// What a data track holds: its own volume if it has one, else what the disc
// opens into, which the other tracks share.
function trackFilesystems(detected: string[], track: number): string[] {
  const own = detected.filter((fs) => viewTrack(fs) === track);
  return own.length ? own : detected.filter((fs) => viewTrack(fs) === null);
}

// The one filesystem to extract when the sidebar selection names one.
//
// "Path Table" is an index of the ISO 9660 tree rather than a tree of its own,
// and save_directory refuses it, telling the caller to use the ISO 9660 view.
// Someone who selects it and asks to extract means the files it indexes, so
// read those instead of failing. Everything else is taken at face value.
function scopedTarget(fs: string, detected: string[]): { name: string; pass: string } {
  if (fs !== "Path Table") return { name: fs, pass: fs };
  return distinctFilesystems(detected).find((t) => t.name === "ISO 9660")
    ?? { name: "ISO 9660", pass: "ISO 9660" };
}

interface CdTextNames {
  title?: string;
  performer?: string;
  songwriter?: string;
  composer?: string;
  arranger?: string;
  message?: string;
}

interface CdText {
  disc: CdTextNames;
  tracks: Record<string, CdTextNames>;
}

// Track titles come off the disc and go straight into filenames, so strip what
// a filesystem cannot take. Windows is the strict one; keeping to its rules
// means a rip is portable rather than only working where it was made.
function safeFileName(name: string): string {
  const cleaned = name
    .replace(/[/\\:*?"<>|]/g, "-")
    // Control characters, and trailing dots or spaces, which Windows silently
    // drops and then cannot open.
    .replace(/[\x00-\x1f]/g, "")
    .trim();
  const encoder = new TextEncoder();
  let bytes = 0;
  let result = "";
  for (const character of cleaned) {
    bytes += encoder.encode(character).length;
    if (bytes > 176) break;
    result += character;
  }
  return result.replace(/[. ]+$/, "");
}

// A name from the disc as one path component, by the same rules the backend
// applies to the last component of a destination. Anything used as a parent
// folder has to be cleaned here: a label such as "Vol 1/2" is otherwise two
// folders, and Windows refuses "Title: Subtitle" outright.
function hostName(name: string): string {
  const clean = name.replace(/[<>:"/\\|?*\x00-\x1f]/g, "_").replace(/[. ]+$/, "");
  return /^(CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])(\.|$)/i.test(clean) ? `_${clean}` : clean;
}

// What save_directory could not read. Everything else was extracted.
interface ExtractReport {
  failed: { path: string; error: string }[];
  failed_count: number;
}

function addReport(total: ExtractReport, part: ExtractReport | null) {
  if (!part) return;
  total.failed.push(...part.failed);
  total.failed_count += part.failed_count;
}

interface AudioEntry {
  track_number: number;
  name: string;
  start_lba: number;
  num_sectors: number;
  size_bytes: number;
  format: string;
  is_data: boolean;
}

interface Ps3IsoInfo {
  is_ps3: boolean;
  encrypted: boolean;
  has_key: boolean;
  key_path: string | null;
}

interface WiiuConvInfo {
  is_wiiu: boolean;
  is_wux: boolean;  // compressed — repackage to raw .wud/.iso
  is_raw: boolean;  // raw (.wud/.iso) — can compress to .wux
  has_key: boolean; // sibling .key present (file-tree extraction available)
}

// Job kinds the runner dispatches on. "toiso"/"toraw"/"tocso" are the generic
// container conversions; the other three predate them and have their own
// commands because they do more than copy bytes.
// Job kinds handled by the one generic `convert_image` command, and the target
// each passes to it.
const CONVERT_TARGET: Partial<Record<ConvKind, string>> = {
  toiso: "raw", toraw: "raw", tocso: "cso", tozso: "zso", merge: "merge", split: "split", chdcue: "chdcue", chdsplit: "chdsplit",
};

type ConvKind = "ps3" | "wiiu" | "wux" | "toiso" | "toraw" | "tocso" | "tozso" | "merge" | "split" | "chdcue" | "chdsplit";

interface BatchItem {
  path: string;
  name: string;
  kind: ConvKind;
  op: string;
  encrypt: boolean;
  out_path: string;
  key_path: string;
  problem: string | null;
  conflict: boolean;
  out_size: number;
}

interface ExtractItem {
  path: string;
  name: string;
  filesystems: string[];
  audio_tracks: number[];
  dest_path: string;
  problem: string | null;
  conflict: boolean;
  out_size: number;
}

interface ExtractPlan {
  items: ExtractItem[];
  bytes_needed: number;
  free_space: number;
  conflicts: number;
}

interface BatchPlan {
  items: BatchItem[];
  bytes_needed: number;
  free_space: number;
  conflicts: number;
  missing_keys: number;
}

interface ConvJob {
  kind: ConvKind;
  inPath: string;
  outPath: string;
  keyPath: string;
  encrypt: boolean;
  name: string;
  status: "pending" | "running" | "done" | "error";
  done: number;
  total: number;
  error?: string;
  verify?: boolean; // wux compression: run round-trip verification afterwards
}

interface DriveInfo {
  name: string;
  device_path: string;
  raw_device_path: string;
  has_disc: boolean;
  volume_name: string | null;
  mount_point: string | null;
}

type NodeType = "root" | "session" | "data_track" | "audio_track" | "filesystem" | "dir";
type ViewMode = "filesystem" | "audio" | "empty-drive";

interface TreeNode {
  name: string;
  path: string;
  nodeType: NodeType;
  children: TreeNode[] | null;
  expanded: boolean;
  /** Which filesystem a folder belongs to. A Mac/PC hybrid can carry the same
   *  path in HFS, ISO 9660 and Joliet, and the path alone cannot tell them
   *  apart — selecting one highlighted all three, and navigating used whichever
   *  filesystem happened to be active rather than the one clicked. */
  fs?: string;
}

interface TrackInfo {
  number: number;
  is_data: boolean;
  mode: string;
  start_lba: number;
  num_sectors: number;
  session: number;
  bin_path: string;
}

interface MountResult {
  mount_point: string;
  device: string;
}

interface EmulatedDrive {
  slot: string;
  device: string;
  image_path: string;
}

interface ColWidths {
  name: number;
  lba: number;
  size: number;
  modified: number;
  save: number;
}

function formatSize(bytes: number): string {
  if (bytes === 0) return "—";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

// Elapsed/total for the player bar. Plain m:ss — the frame precision that
// formatDuration gives a track listing is noise on a moving clock.
function fmtTime(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) seconds = 0;
  const total = Math.floor(seconds);
  return `${Math.floor(total / 60)}:${String(total % 60).padStart(2, "0")}`;
}

function formatDuration(sectors: number): string {
  if (sectors === 0) return "—";
  const totalSeconds = Math.floor(sectors / 75);
  const m = Math.floor(totalSeconds / 60);
  const s = totalSeconds % 60;
  const f = sectors % 75;
  return `${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}.${String(f).padStart(2, "0")}`;
}

// Formats worth double-click previewing in the OS default app. Deliberately a
// whitelist: opening an executable would run it, not preview it.
const PREVIEW_EXTS = [
  // pictures
  "jpg", "jpeg", "png", "gif", "bmp", "tif", "tiff", "webp", "ico", "pcx", "tga", "svg", "heic", "psd",
  // video
  "mp4", "m4v", "mov", "avi", "mkv", "webm", "mpg", "mpeg", "m2v", "wmv", "flv", "ogv", "3gp", "vob",
  // audio
  "mp3", "wav", "flac", "ogg", "aac", "m4a", "wma", "aif", "aiff", "au", "mid", "midi", "voc", "mod", "xm", "s3m", "it",
  // documents
  "pdf", "txt", "rtf", "md", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "epub", "csv", "html", "htm", "xml", "json", "log", "ini", "cfg", "nfo",
  // fonts
  "ttf", "otf",
];

function isPreviewable(name: string): boolean {
  const dot = name.lastIndexOf(".");
  return dot >= 0 && PREVIEW_EXTS.includes(name.slice(dot + 1).toLowerCase());
}

// Self-contained single-file disc-image formats that can be opened in Disc
// Xplorer straight off another disc. Multi-file formats (cue/mds/ccd/gdi…)
// are excluded — their data lives in sibling files we'd have to extract too.
const NESTED_IMAGE_EXTS = ["iso", "img", "bin", "chd", "cdi", "nrg", "mdx", "wbfs", "cso", "ciso", "zso", "ecm", "uif", "wux", "wud", "gcz", "wua", "rvz", "wia", "zip", "tar", "tgz", "nds", "cab", "vpk", "fatx", "skeleton"];

function isNestedImage(name: string): boolean {
  const dot = name.lastIndexOf(".");
  return dot >= 0 && NESTED_IMAGE_EXTS.includes(name.slice(dot + 1).toLowerCase());
}

function mountLabelForImage(path: string, platform: string, filesystems: readonly string[]): string | null {
  const lower = path.toLowerCase();
  const nativeImage = /\.(iso|img)$/.test(lower)
    || (platform === "macos" && /\.(dmg|cdr)$/.test(lower))
    || (platform === "linux" && /\.(cue|mds|mdx|nrg|ccd|toc|b5t|b6t|bwt|c2d|pdi|gi|daa)$/.test(lower));
  if (!nativeImage) return null;

  if (filesystems.includes("XDVDFS")) {
    // An Xbox Redump can expose a standard video partition alongside XDVDFS.
    return filesystems.some(fs => fs === "ISO 9660" || /^UDF(?: |$)/.test(fs))
      ? "Mount Video Partition" : null;
  }

  const browseOnly = ["FATX", "XTAF", "GameCube GCM", "Wii GCM", "3DO OperaFS"];
  if (filesystems.length && filesystems.every(fs => browseOnly.includes(fs))) return null;
  return "Mount Disc Image";
}

// Ask each newly revealed folder whether it has subfolders of its own, so its
// twisty tells the truth instead of appearing on spec and vanishing when the
// folder turns out to be empty. A folder with none gets `children: []`, which is
// what distinguishes "known to be empty" from "not looked at yet" (null).
//
// This costs one listing per folder revealed, so it is skipped for levels wider
// than the cap — a couple of hundred round trips on every expand would be worse
// than an arrow that is briefly optimistic.
const SUBFOLDER_PROBE_LIMIT = 40;

interface FolderListing { entries: DiscEntry[]; damage: string | null }

function listFolder(imagePath: string, dirPath: string, filesystem: string | null, showResourceForks: boolean): Promise<FolderListing> {
  return invoke<FolderListing>("list_folder", { imagePath, dirPath, filesystem, showResourceForks });
}

// Visit everything on the disc, depth first. Returns the folders that could not
// be read in full, so a report built from the rest can say it is incomplete.
async function walkDisc(
  imagePath: string, filesystem: string | null, showForks: boolean, visit: (path: string, entry: DiscEntry) => void,
): Promise<string[]> {
  const unreadable: string[] = [];
  const walk = async (dir: string, parents: number[]): Promise<void> => {
    if (parents.length > 128) { unreadable.push(dir); return; }
    let listing: FolderListing;
    try {
      listing = await listFolder(imagePath, dir, filesystem, showForks);
    } catch { unreadable.push(dir); return; }
    if (listing.damage) unreadable.push(dir);
    for (const e of listing.entries) {
      const p = dir === "/" ? `/${e.name}` : `${dir}/${e.name}`;
      visit(p, e);
      // The path table is one flat list, which includes the root itself.
      if (!e.is_dir || filesystem === "Path Table") continue;
      // A damaged folder can lead back to one it is inside.
      if (e.lba !== 0 && parents.includes(e.lba)) unreadable.push(p);
      else await walk(p, [...parents, e.lba]);
    }
  };
  await walk("/", []);
  return unreadable;
}

async function probeSubfolders(imgPath: string, nodes: TreeNode[], showForks: boolean, filesystem: string | null): Promise<TreeNode[]> {
  const pending = nodes.filter((n) => n.nodeType === "dir" && n.children === null);
  if (pending.length === 0 || pending.length > SUBFOLDER_PROBE_LIMIT) return nodes;
  return Promise.all(nodes.map(async (n) => {
    if (n.nodeType !== "dir" || n.children !== null) return n;
    try {
      const { entries: r } = await listFolder(imgPath, n.path, filesystem, showForks);
      return {
        ...n,
        children: r.filter((e) => e.is_dir).map((e): TreeNode => ({
          name: e.name,
          path: n.path === "/" ? `/${e.name}` : `${n.path}/${e.name}`,
          nodeType: "dir",
          children: null,
          expanded: false,
          fs: n.fs,
        })),
      };
    } catch {
      // Unreadable folder: leave it as unknown rather than claiming it is empty.
      return n;
    }
  }));
}

function TreeItem({
  node, imagePath, selectedPath, selectedFs, onSelect, onToggle, onNodeContextMenu, depth, volumeLabel,
}: {
  node: TreeNode; imagePath: string; selectedPath: string; selectedFs: string;
  onSelect: (path: string, fs?: string) => void; onToggle: (path: string, fs?: string) => void;
  onNodeContextMenu: (node: TreeNode, e: React.MouseEvent) => void; depth: number;
  volumeLabel: string;
}) {
  const isAudio = node.nodeType === "audio_track";
  const isSession = node.nodeType === "session";
  const isDataTrack = node.nodeType === "data_track";
  const isFilesystem = node.nodeType === "filesystem";

  const isPathTableEntry = node.path.startsWith("__pt_");
  const iconName: IconName = isSession || isDataTrack ? "disc-data"
    : isAudio ? "music"
    : isFilesystem ? (node.name === "Path Table" ? "index" : "filesystem")
    : node.nodeType === "dir" ? "folder"
    : "disc";
  const icon = <Icon name={iconName} />;

  const alwaysExpanded = isSession;
  const noArrow = isAudio || alwaysExpanded;

  function handleClick() {
    onSelect(node.path, node.fs);
  }

  // A folder whose children have not been listed yet might still have some, so
  // it gets an arrow on spec; once listed and found empty, the arrow goes away.
  // A filesystem gets a twisty once it has been opened and has something under
  // it — before that, clicking the node itself is what loads its tree, so an
  // optimistic twisty there would expand to nothing. Folders keep the optimistic
  // one, since listing them is exactly what expanding does.
  const canToggle = !noArrow && (isFilesystem
    ? node.children !== null && node.children.length > 0
    : node.children === null || node.children.length > 0);

  function handleArrowClick(e: React.MouseEvent) {
    // Toggling is not navigating: clicking the twisty must not also move the
    // file list, or closing a folder would immediately reopen it.
    e.stopPropagation();
    if (canToggle) onToggle(node.path, node.fs);
  }

  return (
    <div>
      <div
        className={[
          "tree-item",
          // A qualified folder also has to be in the filesystem being browsed, or
          // a hybrid disc's three /MUSIC folders light up together. Nodes with no
          // `fs` come from trees that have only one filesystem — a mounted image
          // or a physical disc — where the path alone is the identity, and
          // comparing against a stale activeFilesystem would stop them
          // highlighting at all.
          node.path === selectedPath && (node.fs === undefined || node.fs === selectedFs)
            ? "tree-item--selected" : "",
          isAudio ? "tree-item--audio" : "",
          isSession ? "tree-item--session" : "",
          isFilesystem ? "tree-item--filesystem" : "",
          isPathTableEntry ? "tree-item--index" : "",
        ].filter(Boolean).join(" ")}
        style={{ paddingInlineStart: `${depth * 16 + 8}px` }}
        onClick={handleClick}
        onContextMenu={(e) => onNodeContextMenu(node, e)}
        title={isPathTableEntry ? tr("Path table entry — go to {0} in ISO 9660", node.name) : undefined}
      >
        <span
          className={`tree-arrow${canToggle ? " tree-arrow--active" : ""}`}
          onClick={handleArrowClick}
          role={canToggle ? "button" : undefined}
          title={canToggle ? (node.expanded ? tr("Collapse") : tr("Expand")) : undefined}
        >
          {canToggle ? (node.expanded ? "▼︎" : "▶︎") : " "}
        </span>
        <span className="tree-icon">{icon}</span>
        {/* The root node names the disc rather than the image file: the disc's own
            volume label when it has one, otherwise the file name. The file name is
            still shown in the path bar above the tree, so nothing is lost. */}
        <span className="tree-label" title={node.nodeType === "root" ? node.name : undefined}>
          {node.nodeType === "root" && volumeLabel ? volumeLabel : shownName(node.name)}
        </span>
      </div>
      {(alwaysExpanded || node.expanded) && node.children && (
        <div>
          {node.children.map((child) => (
            <TreeItem key={child.path} node={child} imagePath={imagePath}
              selectedPath={selectedPath} selectedFs={selectedFs} onSelect={onSelect} onToggle={onToggle}
              onNodeContextMenu={onNodeContextMenu} depth={depth + 1} volumeLabel={volumeLabel} />
          ))}
        </div>
      )}
    </div>
  );
}

function App() {
  const language = useLanguage();
  const [imagePath, setImagePath] = useState<string | null>(null);
  const [sourceImagePath, setSourceImagePath] = useState<string | null>(null);
  const [imageName, setImageName] = useState<string>("");
  const [currentPath, setCurrentPath] = useState("/");
  const [entries, setEntries] = useState<DiscEntry[]>([]);
  const [audioEntries, setAudioEntries] = useState<AudioEntry[]>([]);
  const [viewMode, setViewMode] = useState<ViewMode>("filesystem");
  const [emptyDriveName, setEmptyDriveName] = useState<string | null>(null);
  const [tree, setTree] = useState<TreeNode[]>([]);
  const [cueTracks, setCueTracks] = useState<TrackInfo[]>([]);
  const [activeFilesystem, setActiveFilesystem] = useState<string>("");
  // Every filesystem on the disc, not just the one being browsed. A cue disc
  // with audio opens in audio view with no filesystem selected, so "does this
  // disc have files as well as tracks" cannot be answered from activeFilesystem.
  const [discDetection, setDiscDetection] = useState<{ imagePath: string; filesystems: string[] } | null>(null);
  const discFilesystems = discDetection?.filesystems ?? [];
  // CD-TEXT, when the disc carries it. Most do not, so this is usually empty.
  const [cdText, setCdText] = useState<CdText | null>(null);
  const [sidebarPath, setSidebarPath] = useState<string>("");
  // Contiguous LBA ranges (inclusive) of unreadable/missing sectors, for flagging
  // files located in damaged areas (e.g. partial dumps). Fetched async per image.
  const [damagedRanges, setDamagedRanges] = useState<[number, number][]>([]);
  const [damagedTotal, setDamagedTotal] = useState<number>(0);
  const [showDamagedReport, setShowDamagedReport] = useState(false);
  const [damagedFiles, setDamagedFiles] = useState<{ path: string; size: number; lba: number }[] | null>(null);
  // In-app audio playback: the WAV blob URL + which track it belongs to.
  const [audioUrl, setAudioUrl] = useState<string | null>(null);
  // Play straight into the next audio track when one ends, so a disc can be
  // listened to end-to-end like a CD player.
  const [autoAdvance, setAutoAdvance] = useState(
    () => localStorage.getItem("audioAutoAdvance") !== "false"
  );
  const [audioVolume, setAudioVolume] = useState(() => {
    const v = Number(localStorage.getItem("audioVolume"));
    return Number.isFinite(v) && v >= 0 && v <= 1 ? v : 1;
  });
  const audioElRef = useRef<HTMLAudioElement | null>(null);
  const [isPlaying, setIsPlaying] = useState(false);
  const [audioPos, setAudioPos] = useState(0);
  const [audioDur, setAudioDur] = useState(0);
  const [playingTrack, setPlayingTrack] = useState<number | null>(null);
  const [audioLoading, setAudioLoading] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [warn, setWarn] = useState<string | null>(null);
  const [statusText, setStatusText] = useState("No disc loaded");
  // The disc's own name (the label a CD shows when mounted). Belongs to the
  // filesystem, not the image file, so it changes with the selected view on a
  // hybrid disc — and is empty on discs that carry no label.
  const [volumeLabel, setVolumeLabel] = useState("");
  // 3DO discs only: whether the disc's RSA signature verifies against the retail
  // key. Empty for every other disc.
  const [signatureStatus, setSignatureStatus] = useState("");
  // Read from the bundle rather than hard-coded, so it can't drift from the
  // released version. Shown in the status bar and the window title.
  const [appVersion, setAppVersion] = useState("");
  const [mountedDevice, setMountedDevice] = useState<string | null>(null);
  const [mounting, setMounting] = useState(false);
  const [physicalDiscActive, setPhysicalDiscActive] = useState(false);
  const physicalDriveSelection = useRef(0);
  const audioRequest = useRef(0);
  // Why part of the folder on screen is missing, when the disc is damaged.
  const [folderDamage, setFolderDamage] = useState<string | null>(null);
  // Folders the disc's path table names but none of its folders list.
  const [unlistedFolders, setUnlistedFolders] = useState<string[]>([]);
  // Starting guesses only — measureColumns below replaces them with the real
  // width of the widest value each column can hold, in whatever font the platform
  // actually resolved. Hardcoded pixel widths cannot be right on macOS, Windows
  // and Linux at once, and guessing them from screenshots got Modified truncated
  // and Size bloated in turn.
  const [colWidths, setColWidths] = useState<ColWidths>({
    name: 280, lba: 76, size: 108, modified: 152,
    save: localStorage.getItem("showSelectBoxes") === "1" ? 60 : 34,
  });
  const [theme, setTheme] = useState<"system" | "light" | "dark">(() => {
    const stored = localStorage.getItem("theme") as "system" | "light" | "dark" | null;
    const t = stored || "system";
    if (t !== "system") document.documentElement.setAttribute("data-theme", t);
    return t;
  });
  const startupWindowShown = useRef(false);
  const isDark = theme === "dark" || (theme === "system" && window.matchMedia("(prefers-color-scheme: dark)").matches);
  const appIcon = isDark ? iconDark : iconLight;
  const [dumpOptions, setDumpOptions] = useState(readDumpOptions);
  const [settingsTab, setSettingsTab] = useState<"general" | "dumping" | "advanced">("general");
  const [showSettings, setShowSettings] = useState(false);
  const [showLicenses, setShowLicenses] = useState(false);
  const [audioFormat, setAudioFormat] = useState<AudioFormat>(() => {
    const stored = localStorage.getItem("audioFormat");
    return stored === "flac" || stored === "mp3" || stored === "flac_mp3" ? stored : "wav";
  });
  // Multi-select is a power feature: a checkbox on every row for something most
  // people never batch. Off by default, and the column narrows to just the save
  // arrow when it is off.
  const [showSelect, setShowSelect] = useState(
    () => localStorage.getItem("showSelectBoxes") === "1"
  );
  // HFS records no dependable encoding field, so detection can only guess from
  // the names themselves; this lets the user settle it when the guess is wrong.
  const [hfsEncoding, setHfsEncoding] = useState<"auto" | "roman" | "shift-jis">(
    () => (localStorage.getItem("hfsEncoding") as "auto" | "roman" | "shift-jis") || "auto"
  );
  // Gap handling follows Exact Audio Copy's three modes and its default, so a
  // rip from Disc Xplorer matches what people expect from a ripper.
  const [gapMode, setGapMode] = useState<"previous" | "next" | "leave-out">(
    () => (localStorage.getItem("audioGapMode") as "previous" | "next" | "leave-out") || "previous"
  );
  const [defaultDownloadPath, setDefaultDownloadPath] = useState<string>("");
  const [wiiuKeyPath, setWiiuKeyPath] = useState<string>("");
  const [redumperSource, setRedumperSource] = useState<"internal" | "external">(() => localStorage.getItem("redumperSource") === "external" ? "external" : "internal");
  const [redumperExternalPath, setRedumperExternalPath] = useState<string>(() => localStorage.getItem("redumperExternalPath") || "");
  const [redumperVersion, setRedumperVersion] = useState<string>("");
  const [workspaceMode, setWorkspaceMode] = useState<"browse" | "dump">("browse");
  const [dumpActionsTarget, setDumpActionsTarget] = useState<HTMLDivElement | null>(null);
  const [browseDrive, setBrowseDrive] = useState<DriveInfo | null>(null);
  const [audioCdPreferences, setAudioCdPreferences] = useState(readAudioCdPreferences);
  const audioCd = useAudioCdTools(physicalDiscActive ? null : imagePath, audioEntries, cdText,
    audioCdPreferences, workspaceMode === "browse");

  function updateAudioCdPreferences(change: Partial<typeof audioCdPreferences>) {
    const next = { ...audioCdPreferences, ...change };
    saveAudioCdPreferences(next);
    setAudioCdPreferences(next);
  }

  function updateAudioReportPreference(key: "audio_rip_report" | "audio_ctdb_verify", value: boolean) {
    const options = { ...dumpOptions, [key]: value };
    localStorage.setItem("dumpOptions", JSON.stringify(options));
    setDumpOptions(options);
  }
  const [dumpSelectedDrive, setDumpSelectedDrive] = useState<DriveInfo | null>(null);
  const dump = useDiscDump(!IS_SECTOR_VIEW_WINDOW, dumpOptions.refine_subchannel);
  const [isDragOver, setIsDragOver] = useState(false);
  const [ps3Info, setPs3Info] = useState<Ps3IsoInfo | null>(null);
  const [wiiuConvInfo, setWiiuConvInfo] = useState<WiiuConvInfo | null>(null);
  const [wiiuMenuOpen, setWiiuMenuOpen] = useState(false);
  const [wuxVerify, setWuxVerify] = useState(false);
  // Pending Wii U batch drop awaiting a target-format choice (null = no prompt).
  const [wiiuBatchPaths, setWiiuBatchPaths] = useState<string[] | null>(null);
  const [wiiuBatchVerify, setWiiuBatchVerify] = useState(false);
  const [showConvModal, setShowConvModal] = useState(false);
  // Batch conversion: folders, the plan the backend works out before anything
  // runs, and a log the user can hand back with a bug report.
  const [showBatch, setShowBatch] = useState(false);
  const [showBatchExtract, setShowBatchExtract] = useState(false);
  const [bxSrcs, setBxSrcs] = useState<string[]>(() => loadPaths("bxSrcs"));
  const [bxOut, setBxOut] = useState(() => localStorage.getItem("bxOut") || "");
  const [bxRecursive, setBxRecursive] = useState(true);
  const [bxConflict, setBxConflict] = useState<"skip" | "rename" | "overwrite">("rename");
  // What to take off each disc. "only" is for a shelf of mixed-mode discs being
  // ripped for their music, where the data track is not the point.
  const [bxAudio, setBxAudio] = useState<"with" | "only" | "none">("with");
  const [bxPlan, setBxPlan] = useState<ExtractPlan | null>(null);
  const [bxScanning, setBxScanning] = useState(false);
  // Invalidate synchronously: an event handler can still hold the previous render's plan.
  const bxScanRef = useRef(0);
  const bxReadyPlanRef = useRef<ExtractPlan | null>(null);
  const [bxError, setBxError] = useState<string | null>(null);
  const [bxLog, setBxLog] = useState<string[]>([]);
  const [bxSummary, setBxSummary] = useState<{ text: string; failed: boolean } | null>(null);
  const [bxRunning, setBxRunning] = useState(false);
  const [bxStatus, setBxStatus] = useState("");
  const bxCancelRef = useRef(false);
  // The drag-drop listener is registered once, so it cannot read these from
  // state without going stale. Refs keep them current.
  const showBatchRef = useRef(false);
  const showBxRef = useRef(false);
  const [batchDragOver, setBatchDragOver] = useState(false);
  // Holds the batch window today and the format conversions on the TODO, so the
  // toolbar does not grow a button per conversion.
  const [showTools, setShowTools] = useState(false);
  const toolsMenuRef = useRef<HTMLDivElement>(null);
  const [batchSrcs, setBatchSrcs] = useState<string[]>(() => loadPaths("batchSrcs"));
  const [batchOut, setBatchOut] = useState(() => localStorage.getItem("batchOut") || "");
  const [batchKeys, setBatchKeys] = useState(() => localStorage.getItem("batchKeys") || "");
  const [batchRecursive, setBatchRecursive] = useState(true);
  const [batchConflict, setBatchConflict] = useState<"skip" | "rename" | "overwrite">("rename");
  const [batchTarget, setBatchTarget] = useState(() => localStorage.getItem("batchTarget") || "auto");
  const [batchPlan, setBatchPlan] = useState<BatchPlan | null>(null);
  const [batchScanning, setBatchScanning] = useState(false);
  // Invalidate synchronously: an event handler can still hold the previous render's plan.
  const batchScanRef = useRef(0);
  const batchReadyPlanRef = useRef<BatchPlan | null>(null);
  const [batchError, setBatchError] = useState<string | null>(null);
  // The per-file log is kept for "Copy log", which is what a bug report needs,
  // but not shown: a folder of 200 images would fill the window with lines
  // nobody reads while it runs. What is shown is one line saying how it went.
  const [batchLog, setBatchLog] = useState<string[]>([]);
  const [batchSummary, setBatchSummary] = useState<{ text: string; failed: boolean } | null>(null);
  const [convJobs, setConvJobs] = useState<ConvJob[]>([]);
  const convListRef = useRef<HTMLDivElement>(null);
  const [convRunning, setConvRunning] = useState(false);
  const convCancelledRef = useRef(false);
  const [convCancelling, setConvCancelling] = useState(false);
  const [showExtractModal, setShowExtractModal] = useState(false);
  const [extractRunning, setExtractRunning] = useState(false);
  const [extractCancelling, setExtractCancelling] = useState(false);
  const [extractDone, setExtractDone] = useState(false);
  const [extractFailures, setExtractFailures] = useState<ExtractReport | null>(null);
  const [extractCancellable, setExtractCancellable] = useState(false);
  // Ripping a CD to FLAC takes long enough that a bare spinner reads as a hang,
  // so the audio pass names the track it is on. Blank for filesystem extraction,
  // which has no per-file reporting.
  const [extractStatus, setExtractStatus] = useState("");
  // Name of a just-saved zero-byte file, for the "empty by design" notice.
  const [emptyFileNotice, setEmptyFileNotice] = useState<string | null>(null);
  const [missingCueNotice, setMissingCueNotice] = useState(false);
  const [skipEmptyFileNotice, setSkipEmptyFileNotice] = useState(
    () => localStorage.getItem("skipEmptyFileNotice") === "true"
  );
  const [skeletonImagePath, setSkeletonImagePath] = useState<string | null>(null);
  const [entryTool, setEntryTool] = useState<EntryToolRequest | null>(null);
  const [discInfoPath, setDiscInfoPath] = useState<string | null>(null);
  const [dateReport, setDateReport] = useState<DateReport | "loading" | null>(null);
  // Custom right-click menu ("Download"); replaces the webview default.
  const [ctxMenu, setCtxMenu] = useState<
    { x: number; y: number; items: { label: string; title?: string; icon?: IconName; run: () => void }[] } | null
  >(null);
  // How to write CD-XA streaming files. "ask" prompts the first time a extraction
  // actually contains some; picking "remember this choice" in that prompt stores the
  // mode here so it stops asking. Changeable in Settings, including back to "ask".
  const [xaDefault, setXaDefault] = useState<"ask" | 0 | 1 | 2>(() => {
    const v = localStorage.getItem("xaDefaultMode");
    return v === "0" || v === "1" || v === "2" ? (Number(v) as 0 | 1 | 2) : "ask";
  });
  // An extraction is waiting on that choice; holds what to run once it's made.
  const [xaPrompt, setXaPrompt] = useState<{ count: number; run: (mode: number) => void } | null>(null);
  const [xaRemember, setXaRemember] = useState(false);
  // Bulk-save selection (per current folder; keyed by entry name).
  const [selected, setSelected] = useState<Set<string>>(new Set());
  // Stops the batch loop between items when the user cancels.
  const extractCancelRef = useRef(false);

  // How to handle Apple/Mac resource forks (ISO9660 associated files), IsoBuster-style.
  //  hide        — one row per file, forks dropped (default)
  //  list        — forks shown as separate ".[R]" rows
  //  appledouble — forks hidden from the list, but extraction writes ._NAME sidecars
  type ForkMode = "hide" | "list" | "appledouble";
  const [forkMode, setForkMode] = useState<ForkMode>(
    () => (localStorage.getItem("forkMode") as ForkMode) || "hide"
  );
  const [platform, setPlatform] = useState<string>("");
  const mountLabel = sourceImagePath && discDetection?.imagePath === sourceImagePath
    ? mountLabelForImage(sourceImagePath, platform, discFilesystems) : null;
  const [showCdemuPrompt, setShowCdemuPrompt] = useState(false);
  const [cdemuInstalling, setCdemuInstalling] = useState(false);
  const [cdemuInstallMsg, setCdemuInstallMsg] = useState<string | null>(null);
  const [cdemuInstallOk, setCdemuInstallOk] = useState(false);
  const [emulatedDrives, setEmulatedDrives] = useState<EmulatedDrive[]>([]);
  const [emulating, setEmulating] = useState(false);
  const [svParams, setSvParams] = useState<{ imagePath: string; lba: number; compareImagePath?: string | null } | null>(null);
  const [availableUpdate, setAvailableUpdate] = useState<Update | null>(null);
  const [installingUpdate, setInstallingUpdate] = useState(false);
  const [updatePhase, setUpdatePhase] = useState<"downloading" | "installing">("downloading");
  const updateInstallStarted = useRef(false);
  // React's development strict mode mounts effects twice.  An update check is a
  // launch action, rather than a component-mount action, so keep it to one
  // request and one possible prompt per app process.
  const updateCheckStarted = useRef(false);

  useEffect(() => {
    if (IS_SECTOR_VIEW_WINDOW || updateCheckStarted.current) return;
    let current = true;
    void (async () => {
      // Let development Strict Mode replay the effect before starting I/O.
      await Promise.resolve();
      if (!current || updateCheckStarted.current) return;
      updateCheckStarted.current = true;
      try {
        const update = await checkForUpdate({ timeout: 10_000 });
        if (!current) { await update?.close(); return; }
        if (!update) return;
        setAvailableUpdate(update);
      } catch (error) {
        // Updates are a convenience. Do not turn an offline connection or a
        // temporary GitHub failure into an application error.
        console.warn("Could not check for Disc Xplorer updates:", error);
      }
    })();
    return () => { current = false; };
  }, []);

  // Keep the plugin resource alive while its launch-screen tile is usable, then
  // release it if the view goes away before installation begins.
  useEffect(() => () => { void availableUpdate?.close(); }, [availableUpdate]);

  const installAvailableUpdate = useCallback(async () => {
    if (!availableUpdate || updateInstallStarted.current) return;
    updateInstallStarted.current = true;
    setError(null);
    setUpdatePhase("downloading");
    setInstallingUpdate(true);
    try {
      await invoke("check_update_install_location");
      await availableUpdate.downloadAndInstall(event => {
        if (event.event === "Finished") setUpdatePhase("installing");
      }, { timeout: 120_000 });
      // The macOS updater replaces the app bundle but deliberately leaves this
      // process running. Restart via our Rust command so every platform opens
      // the new bundle as soon as installation has completed.
      await invoke("relaunch_after_update");
    } catch (error) {
      // An interrupted package download leaves the current, verified install in
      // place. Keep the tile available so the person can try again.
      updateInstallStarted.current = false;
      setInstallingUpdate(false);
      const reason = typeof error === "string" ? error : error instanceof Error ? error.message : JSON.stringify(error);
      setError(tr("Update failed: {0}", localizeMessage(reason)));
      console.warn("Could not install the Disc Xplorer update:", error);
    }
  }, [availableUpdate]);

  useEffect(() => {
    if (!IS_SECTOR_VIEW_WINDOW) return;
    invoke<{ image_path: string; lba: number; compare_image_path: string | null } | null>("claim_sector_view_params").then(p => {
      if (p) setSvParams({ imagePath: p.image_path, lba: p.lba, compareImagePath: p.compare_image_path });
    });
  }, []);

  const dragRef = useRef<{ col: keyof ColWidths; startX: number; startWidth: number } | null>(null);
  const [sidebarWidth, setSidebarWidth] = useState<number>(() => {
    const stored = Number(localStorage.getItem("sidebarWidth"));
    return Number.isFinite(stored) && stored >= 140 ? stored : 220;
  });
  const contentRef = useRef<HTMLDivElement>(null);
  const sidebarDragRef = useRef<{ startX: number; startWidth: number } | null>(null);
  const headWrapRef = useRef<HTMLDivElement>(null);
  const settingsGearRef = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    invoke<string>("get_platform").then(setPlatform);
  }, []);

  // Selection is per-folder: any change to the listing clears it.
  useEffect(() => {
    setSelected(new Set());
  }, [entries]);

  // Suppress the webview's default context menu everywhere; our own menu is
  // attached where right-click has meaning (tree nodes, file rows).
  useEffect(() => {
    const block = (e: MouseEvent) => e.preventDefault();
    document.addEventListener("contextmenu", block);
    return () => document.removeEventListener("contextmenu", block);
  }, []);

  // Show the running version in the title bar. Read from the bundle rather than
  // hard-coded, so it can't drift from the released version. Needs the
  // core:window:allow-set-title capability — the default window permission set is
  // read-only, and without it this call is rejected.
  useEffect(() => {
    if (IS_SECTOR_VIEW_WINDOW) return;
    getVersion()
      .then((v) => {
        setAppVersion(v);
      })
      .catch((err) => console.warn("Could not read app version:", err));
  }, []);

  const hasIso = discFilesystems.includes("ISO 9660");
  useEffect(() => {
    setUnlistedFolders([]);
    if (!imagePath || !hasIso || physicalDiscActive) return;
    let stale = false;
    invoke<string[]>("unlisted_folders", { imagePath })
      .then((found) => { if (!stale) setUnlistedFolders(found); })
      .catch((err) => console.warn("Could not check for unlisted folders:", err));
    return () => { stale = true; };
  }, [imagePath, hasIso, physicalDiscActive]);

  // CD-TEXT for the loaded disc. Most discs carry none, so an empty result is
  // the norm and simply leaves tracks named "Track NN".
  useEffect(() => {
    setCdText(null);
    if (!imagePath || physicalDiscActive) return;
    let stale = false;
    const numbers = cueTracks.map((t) => t.number).filter((n) => n <= 255);
    const lastTrack = numbers.length ? Math.max(...numbers) : null;
    invoke<CdText>("disc_cdtext", { imagePath, lastTrack })
      .then((t) => {
        if (stale) return;
        const any = t && (Object.keys(t.tracks ?? {}).length > 0 || !!t.disc?.title);
        setCdText(any ? t : null);
      })
      .catch(() => { if (!stale) setCdText(null); });
    return () => { stale = true; };
  }, [imagePath, cueTracks, physicalDiscActive]);

  // Opened from the OS: double-clicking an associated disc image, or "Open with".
  // The launch path is collected here rather than pushed from Rust because the
  // window may not exist yet when the process starts; later opens (a second
  // double-click while we're already running) arrive as an event instead.
  useEffect(() => {
    if (IS_SECTOR_VIEW_WINDOW) return;
    let cancelled = false;
    invoke<string | null>("take_pending_open")
      .then((path) => { if (path && !cancelled) openImageAtPath(path); })
      .catch(() => {});
    const unlisten = listen<string>("open-disc-image", (e) => {
      if (e.payload) openImageAtPath(e.payload);
    });
    return () => { cancelled = true; unlisten.then((f) => f()).catch(() => {}); };
  }, []);

  useEffect(() => {
    if (xaDefault === "ask") localStorage.removeItem("xaDefaultMode");
    else localStorage.setItem("xaDefaultMode", String(xaDefault));
  }, [xaDefault]);

  useEffect(() => {
    localStorage.setItem("audioAutoAdvance", String(autoAdvance));
  }, [autoAdvance]);

  // The element is rebuilt for each track (keyed on the blob URL), so the volume
  // has to be reapplied rather than set once.
  useEffect(() => {
    localStorage.setItem("audioVolume", String(audioVolume));
    if (audioElRef.current) audioElRef.current.volume = audioVolume;
  }, [audioVolume, audioUrl]);

  useEffect(() => {
    if (!imagePath) { setSignatureStatus(""); return; }
    let stale = false;
    invoke<string>("threedo_signature_status", { imagePath, filesystem: activeFilesystem || null })
      .then((text) => { if (!stale) setSignatureStatus(text); })
      .catch(() => { if (!stale) setSignatureStatus(""); });
    return () => { stale = true; };
  }, [imagePath, activeFilesystem]);

  useEffect(() => {
    if (!imagePath) { setVolumeLabel(""); return; }
    let stale = false;
    invoke<string>("disc_volume_label", { imagePath, filesystem: activeFilesystem || null })
      .then((text) => { if (!stale) setVolumeLabel(text); })
      .catch(() => { if (!stale) setVolumeLabel(""); });
    return () => { stale = true; };
  }, [imagePath, activeFilesystem]);

  useEffect(() => {
    localStorage.setItem("audioGapMode", gapMode);
  }, [gapMode]);

  // Keep a ref so directory-listing/extraction callbacks read the current value
  // without being recreated; persist and reload the current directory on change.
  const forkModeRef = useRef(forkMode);
  useEffect(() => {
    forkModeRef.current = forkMode;
    localStorage.setItem("forkMode", forkMode);
    if (imagePath && viewMode === "filesystem") loadDirectory(imagePath, currentPath);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [forkMode]);

  useEffect(() => {
    localStorage.setItem("showSelectBoxes", showSelect ? "1" : "0");
    // The table is width:100% with table-layout:fixed, so the pixels the column
    // gives up are redistributed across the others — no gap where the boxes were.
    setColWidths((w) => ({ ...w, save: showSelect ? 60 : 34 }));
    // A selection left behind would keep driving "Save Selected" from a column
    // that is no longer on screen.
    if (!showSelect) setSelected(new Set());
  }, [showSelect]);

  // Fit LBA, Size and Modified to what the current listing actually holds,
  // rather than to the widest value the format allows. Sizing for a
  // hypothetical 4 GB file leaves a wide, mostly empty column on a disc whose
  // files are five digits long, and every spare pixel in a left-aligned column
  // piles up as a gap before the download arrow.
  //
  // Measuring beats arithmetic here: it follows whatever font the platform
  // resolved and whatever text scaling is in effect, neither of which a
  // hardcoded pixel width can know. Only the longest string is measured — for
  // digits and fixed-format dates, longest is widest — so this costs two
  // measurements, not one per row.
  useEffect(() => {
    const PAD = 24;      // .file-table td padding, 12px each side
    const HEADROOM = 6;  // so a slightly wider glyph never trips the ellipsis
    const probe = document.createElement("span");
    probe.style.cssText = "position:absolute;visibility:hidden;white-space:pre;top:-9999px;left:-9999px";
    probe.style.font = `11px ${getComputedStyle(document.body).fontFamily}`;
    document.body.appendChild(probe);
    const measure = (t: string) => { probe.textContent = t; return probe.getBoundingClientRect().width; };
    const longest = (vals: string[]) => vals.reduce((a, b) => (b.length > a.length ? b : a), "");
    const fit = (vals: string[], header: string) =>
      Math.ceil(Math.max(measure(longest(vals)), measure(header)) + PAD + HEADROOM);

    const next = viewMode === "audio"
      ? {
          lba: fit(audioEntries.map((e) => e.start_lba.toLocaleString()), "Start Sector"),
          size: fit(audioEntries.map((e) => (e.is_data ? formatSize(e.size_bytes) : formatDuration(e.num_sectors))), "Duration"),
          modified: fit(audioEntries.map((e) => e.format), "Format"),
        }
      : {
          lba: fit(entries.map((e) => ((e.is_dir && e.lba === 0) || (!e.is_dir && e.size_bytes === 0) ? "—" : String(e.lba))), "LBA"),
          size: fit(entries.map((e) => (e.is_dir ? "—" : e.size_bytes.toLocaleString())), "Size"),
          modified: fit(entries.map((e) => e.modified), "Modified"),
        };
    probe.remove();
    setColWidths((c) => ({ ...c, ...next }));
  }, [entries, audioEntries, viewMode]);

  // The header sits outside the scrolling area so the scrollbar runs beside the
  // rows alone. The cost is that it no longer moves when the rows scroll
  // sideways, so mirror the body's horizontal offset onto it. Columns fit their
  // contents, so this rarely comes up — but a narrow window makes it possible.
  useEffect(() => {
    const body = contentRef.current;
    if (!body) return;
    const sync = () => {
      const head = headWrapRef.current;
      if (head) head.scrollLeft = body.scrollLeft;
    };
    body.addEventListener("scroll", sync, { passive: true });
    return () => body.removeEventListener("scroll", sync);
  }, []);

  // Push the encoding choice to the backend and re-read the listing, so a
  // correction shows immediately rather than after reopening the disc.
  useEffect(() => {
    const mode = hfsEncoding === "roman" ? 1 : hfsEncoding === "shift-jis" ? 2 : 0;
    localStorage.setItem("hfsEncoding", hfsEncoding);
    invoke("set_hfs_encoding", { mode })
      .then(() => {
        if (imagePath && viewMode === "filesystem") loadDirectory(imagePath, currentPath);
      })
      .catch(() => {});
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hfsEncoding]);

  useEffect(() => {
    localStorage.setItem("theme", theme);
    if (theme === "system") {
      document.documentElement.removeAttribute("data-theme");
    } else {
      document.documentElement.setAttribute("data-theme", theme);
    }
    const tauriTheme = theme === "light" ? "light" : theme === "dark" ? "dark" : null;
    const currentWindow = getCurrentWindow();
    void currentWindow.setTheme(tauriTheme).catch(() => {}).then(() => {
      // Windows otherwise exposes WebView2's blank white surface before React
      // and the saved theme are ready. All windows start hidden and are revealed
      // after this first committed render. Do not wait on animation frames:
      // hidden webviews can suspend them entirely.
      if (!startupWindowShown.current) {
        startupWindowShown.current = true;
        void currentWindow.show().catch(error => console.warn("Could not show Disc Xplorer:", error));
      }
    });
  }, [theme]);

  useEffect(() => {
    if (showSettings && !redumperVersion) {
      fetchRedumperVersion(redumperSource, redumperExternalPath);
    }
  }, [showSettings]);

  useEffect(() => {
    if (platform !== "linux") return;
    invoke<boolean>("check_cdemu_installed").then(installed => {
      if (!installed) setShowCdemuPrompt(true);
    });
  }, [platform]);


  useEffect(() => {
    function handleOutsideClick(e: MouseEvent) {
      if (toolsMenuRef.current && !toolsMenuRef.current.contains(e.target as Node)) {
        setShowTools(false);
      }
    }
    function handleEscape(e: KeyboardEvent) {
      if (e.key === "Escape") setShowTools(false);
    }
    if (showTools) {
      document.addEventListener("mousedown", handleOutsideClick);
      document.addEventListener("keydown", handleEscape);
    }
    return () => {
      document.removeEventListener("mousedown", handleOutsideClick);
      document.removeEventListener("keydown", handleEscape);
    };
  }, [showTools]);

  function closeSettings() {
    setShowSettings(false);
    requestAnimationFrame(() => settingsGearRef.current?.focus());
  }

  async function installCdemu() {
    setCdemuInstalling(true);
    setCdemuInstallMsg(null);
    try {
      const msg = await invoke<string>("install_cdemu");
      setCdemuInstallMsg(msg);
      setCdemuInstallOk(true);
    } catch (e) {
      setCdemuInstallMsg(String(e));
      setCdemuInstallOk(false);
    } finally {
      setCdemuInstalling(false);
    }
  }

  async function pickDownloadLocation() {
    const dir = await open({ directory: true, title: tr("Set Default Download Location") });
    if (dir) setDefaultDownloadPath(dir as string);
  }

  async function pickWiiuKey() {
    const file = await open({ filters: [{ name: tr("Key file"), extensions: ["key"] }], title: tr("Select Wii U Common Key File") });
    if (file) {
      const path = file as string;
      setWiiuKeyPath(path);
      invoke("set_wiiu_key_path", { path });
    }
  }

  // Clear the "no Wii U common key" warning as soon as a key is set, via any path.
  useEffect(() => {
    if (wiiuKeyPath) {
      setWarn(w => (w && w.includes("Wii U common key")) ? null : w);
    }
  }, [wiiuKeyPath]);

  async function fetchRedumperVersion(source: string, externalPath: string) {
    // Internal binary's build is known at compile time — no need to probe it.
    if (source === "internal") {
      setRedumperVersion(REDUMPER_INTERNAL_VERSION);
      return;
    }
    setRedumperVersion("Checking…");
    try {
      const v = await invoke<string>("get_redumper_version", {
        source,
        externalPath: externalPath || null,
      });
      setRedumperVersion(v);
    } catch (e) {
      setRedumperVersion(String(e));
    }
  }

  async function pickRedumperExternal() {
    const file = await open({ title: tr("Select redumper binary") });
    if (file) {
      const path = file as string;
      setRedumperExternalPath(path);
      fetchRedumperVersion("external", path);
    }
  }

  function handleRedumperSourceChange(src: "internal" | "external") {
    setRedumperSource(src);
    fetchRedumperVersion(src, src === "internal" ? "" : redumperExternalPath);
  }

  function enterDumpMode() {
    setShowSettings(false);
    setShowTools(false);
    setWorkspaceMode("dump");
  }

  useEffect(() => {
    if (IS_SECTOR_VIEW_WINDOW) return;
    const off = listen("dump-close-blocked", () => {
      setShowSettings(false);
      setWorkspaceMode("dump");
      dump.setError("A dump is still running. Stop it before closing Disc Xplorer.");
    });
    return () => { void off.then(unlisten => unlisten()); };
  }, []);

  useEffect(() => {
    localStorage.setItem("redumperSource", redumperSource);
    localStorage.setItem("redumperExternalPath", redumperExternalPath);
  }, [redumperSource, redumperExternalPath]);

  // Drag the line between the tree and the file list. Clamped so neither side
  // can be squeezed to nothing, and remembered for next launch.
  function onSidebarResizeStart(e: React.MouseEvent) {
    e.preventDefault();
    sidebarDragRef.current = { startX: e.clientX, startWidth: sidebarWidth };
    document.body.style.cursor = "col-resize";
    function onMove(ev: MouseEvent) {
      const d = sidebarDragRef.current;
      if (!d) return;
      const max = Math.max(200, window.innerWidth - 320);
      setSidebarWidth(Math.min(max, Math.max(140, d.startWidth + ev.clientX - d.startX)));
    }
    function onUp() {
      sidebarDragRef.current = null;
      document.body.style.cursor = "";
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    }
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
  }

  useEffect(() => {
    localStorage.setItem("sidebarWidth", String(sidebarWidth));
  }, [sidebarWidth]);

  function onResizeStart(col: keyof ColWidths, e: React.MouseEvent) {
    e.preventDefault();
    dragRef.current = { col, startX: e.clientX, startWidth: colWidths[col] };
    function onMove(e: MouseEvent) {
      if (!dragRef.current) return;
      const delta = e.clientX - dragRef.current.startX;
      setColWidths((prev) => ({
        ...prev,
        [dragRef.current!.col]: Math.max(48, dragRef.current!.startWidth + delta),
      }));
    }
    function onUp() {
      dragRef.current = null;
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    }
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
  }

  const navIdRef = useRef(0);

  // Fetch the damaged-sector map whenever the open image changes (async; the red-X
  // overlay appears once it resolves). Backend returns [] for healthy/non-raw images.
  useEffect(() => {
    if (!imagePath) { setDamagedRanges([]); setDamagedTotal(0); return; }
    let cancelled = false;
    invoke<{ total_sectors: number; ranges: [number, number][] }>("disc_damaged_lba_ranges", { imagePath })
      .then((r) => { if (!cancelled) { setDamagedRanges(r.ranges); setDamagedTotal(r.total_sectors); } })
      .catch(() => { if (!cancelled) { setDamagedRanges([]); setDamagedTotal(0); } });
    return () => { cancelled = true; };
  }, [imagePath]);

  // The damaged-sector map is keyed on absolute disc-sector LBAs. Only the ISO 9660
  // family exposes `entry.lba` as a real disc sector — HFS reports a CNID, UDF a
  // partition-relative block, etc. Comparing those against the sector map is
  // meaningless and produces false positives, so restrict the check to ISO views.
  // ("" = single-filesystem image, which is always ISO 9660.)
  const SECTOR_ADDRESSED_FS = new Set(["", "ISO 9660", "Joliet", "Rock Ridge", "El Torito", "Path Table"]);

  // A file is "damaged" if its sector extent overlaps any missing-sector range.
  function isDamaged(entry: DiscEntry): boolean {
    if (entry.is_dir || entry.lba <= 0 || damagedTotal <= 0) return false;
    if (!SECTOR_ADDRESSED_FS.has(activeFilesystem) && viewTrack(activeFilesystem) === null) return false;
    // Zero-length files can't be damaged — nothing is ever read. Mastering
    // tools also leave junk in the extent field of 0-byte entries (nothing
    // dereferences it), so the LBA checks below would false-positive.
    if (entry.size_bytes === 0) return false;
    // Starts past the end of the dumped data — an interrupted/truncated dump
    // stops mid-disc, so a file whose extent begins beyond it is missing. Uses the
    // exact start LBA (a complete image never has a file starting past its own end),
    // so this can't false-positive the way an inflated end estimate would.
    if (entry.lba >= damagedTotal) return true;
    const sectors = Math.max(1, Math.ceil(entry.size_bytes / 2048));
    const end = entry.lba + sectors - 1;
    // Extent runs past the dumped end — a truncated dump cuts the file's tail.
    // Gated on the image showing other damage, so a complete disc where an
    // XA-inflated sector estimate overshoots the end can't false-flag.
    if (damagedRanges.length > 0 && end >= damagedTotal) return true;
    // Overlaps a missing-sector gap within the dumped range.
    for (const [s, e] of damagedRanges) {
      if (s > end) break;
      if (e >= entry.lba) return true;
    }
    return false;
  }

  // Bucket the damage map into `n` segments for a compact good/bad visualization.
  function damageBuckets(n: number): boolean[] {
    const buckets = new Array(n).fill(false);
    if (damagedTotal <= 0) return buckets;
    for (const [s, e] of damagedRanges) {
      const b0 = Math.floor((s / damagedTotal) * n);
      const b1 = Math.min(n - 1, Math.floor((e / damagedTotal) * n));
      for (let b = Math.max(0, b0); b <= b1; b++) buckets[b] = true;
    }
    return buckets;
  }

  function reportUnreadable(folders: string[]) {
    if (folders.length === 0) return;
    const shown = folders.slice(0, 20).join("; ");
    setError(tr("Folders that could not be fully read: {0}", folders.length > 20 ? `${shown}; …` : shown));
  }

  // Walk the whole disc and collect every file that overlaps a damaged sector.
  async function buildDamagedReport() {
    if (!imagePath) return;
    setShowDamagedReport(true);
    setDamagedFiles(null);
    const fsName = activeFilesystem || null;
    const found: { path: string; size: number; lba: number }[] = [];
    reportUnreadable(await walkDisc(imagePath, fsName, forkModeRef.current === "list", (p, e) => {
      if (!e.is_dir && isDamaged(e)) found.push({ path: p, size: e.size_bytes, lba: e.lba });
    }));
    found.sort((a, b) => a.lba - b.lba);
    setDamagedFiles(found);
  }

  // Export a catalog of the whole disc. Format is inferred from the chosen file
  // extension (.csv / .json / .xml[DFXML] / .txt).
  async function exportFileList() {
    if (!imagePath) return;
    const dest = await save({
      defaultPath: `${imageName || "disc"}_filelist.csv`,
      filters: [
        { name: "CSV", extensions: ["csv"] },
        { name: "JSON", extensions: ["json"] },
        { name: "Text", extensions: ["txt"] },
        { name: "DFXML", extensions: ["xml"] },
      ],
    });
    if (!dest || typeof dest !== "string") return;
    const fsName = activeFilesystem || null;
    type Row = { path: string; type: "dir" | "file"; size: number; lba: number; modified: string };
    const rows: Row[] = [];
    const unreadable = await walkDisc(imagePath, fsName, forkModeRef.current === "list", (p, e) => {
      rows.push({ path: p, type: e.is_dir ? "dir" : "file", size: e.is_dir ? 0 : e.size_bytes, lba: e.lba, modified: e.modified });
    });

    const ext = dest.split(".").pop()?.toLowerCase();
    const xmlEsc = (s: string) => s.replace(/[<>&'"]/g, (c) => ({ "<": "&lt;", ">": "&gt;", "&": "&amp;", "'": "&apos;", '"': "&quot;" }[c]!));
    const csvCell = (s: string) => /[",\n]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s;
    let content: string;
    if (ext === "json") {
      content = JSON.stringify({ image: imageName, filesystem: activeFilesystem, files: rows }, null, 2);
    } else if (ext === "xml") {
      content = `<?xml version="1.0" encoding="UTF-8"?>\n<dfxml version="1.2.0">\n  <source><image_filename>${xmlEsc(imageName)}</image_filename></source>\n  <volume>\n` +
        rows.filter((r) => r.type === "file").map((r) =>
          `    <fileobject>\n      <filename>${xmlEsc(r.path)}</filename>\n      <filesize>${r.size}</filesize>\n      <mtime>${xmlEsc(r.modified)}</mtime>\n    </fileobject>\n`).join("") +
        `  </volume>\n</dfxml>\n`;
    } else if (ext === "txt") {
      content = rows.map((r) => `${r.path}${r.type === "dir" ? "/" : ""}\t${r.type === "file" ? r.size : ""}\t${r.lba}\t${r.modified}`).join("\n") + "\n";
    } else {
      content = "path,type,size,lba,modified\n" + rows.map((r) => [r.path, r.type, String(r.size), String(r.lba), r.modified].map(csvCell).join(",")).join("\n") + "\n";
    }
    try {
      await invoke("write_text_file", { destPath: dest, content });
      reportUnreadable(unreadable);
    } catch (e) { setError(String(e)); }
  }

  // Reveal the current location in the sidebar tree: expand the active filesystem
  // node and the chain of folders down to `dirPath`, and highlight the current
  // folder (or the filesystem node itself at the root). Driven from loadDirectory
  // so it stays in sync no matter how the user navigated (tree, list, breadcrumb,
  // Up). `currentSubdirs` is the already-loaded listing of `dirPath`, reused to
  // avoid re-fetching the deepest level.
  const syncSidebarTree = useCallback(async (
    imgPath: string, dirPath: string, fsName: string, myId: number, currentSubdirs: DiscEntry[],
  ) => {
    const fsPath = fsName ? `__fs_${fsName.toLowerCase().replace(/ /g, "_")}` : "";
    const segs = dirPath.split("/").filter(Boolean);

    const listSubdirNames = async (dp: string): Promise<string[]> => {
      try {
        const { entries: r } = await listFolder(imgPath, dp, fsName || null, forkModeRef.current === "list");
        return r.filter((e) => e.is_dir).map((e) => e.name);
      } catch { return []; }
    };

    const buildLevel = async (parentPath: string, depth: number, names: string[]): Promise<TreeNode[]> =>
      Promise.all(names.map(async (nm): Promise<TreeNode> => {
        const nodePath = parentPath === "/" ? `/${nm}` : `${parentPath}/${nm}`;
        const onPath = depth < segs.length && segs[depth] === nm;
        if (!onPath) return { name: nm, path: nodePath, nodeType: "dir", children: null, expanded: false, fs: fsName };
        if (depth + 1 === segs.length) {
          // This node is the current folder: show its subdirs (collapsed).
          const kids = currentSubdirs.filter((e) => e.is_dir)
            .map((e): TreeNode => ({ name: e.name, path: `${nodePath}/${e.name}`, nodeType: "dir", children: null, expanded: false, fs: fsName }));
          // `kids` may be empty, and that is worth recording: [] says "looked,
          // nothing there" where null would say "not looked at yet" and earn the
          // folder a twisty it does not deserve.
          return { name: nm, path: nodePath, nodeType: "dir", children: kids, expanded: kids.length > 0, fs: fsName };
        }
        // On-path ancestor: recurse.
        const children = await buildLevel(nodePath, depth + 1, await listSubdirNames(nodePath));
        return { name: nm, path: nodePath, nodeType: "dir", children, expanded: true, fs: fsName };
      }));

    // The Path Table is an index of every directory on the disc, listed as full
    // paths — not a hierarchy, and the backend serves it only at the root. Its
    // entries appear in the tree as flat leaves: no twisty, since they have
    // nothing beneath them, and a `__pt_` path so selecting one highlights it
    // without navigating into a listing that would come back empty. Built as
    // real folders instead, the "/" entry expanded into a copy of the whole
    // index, and again inside that, forever.
    const rootNames = fsName === "Path Table"
      ? []
      : segs.length === 0
        ? currentSubdirs.filter((e) => e.is_dir).map((e) => e.name)
        : await listSubdirNames("/");
    const topChildren = fsName === "Path Table"
      ? currentSubdirs.filter((e) => e.is_dir).map((e): TreeNode => ({
          name: e.name,
          path: `__pt_${e.name}`,
          nodeType: "dir",
          children: [],
          expanded: false,
          fs: fsName,
        }))
      : await probeSubfolders(
          imgPath, await buildLevel("/", 0, rootNames), forkModeRef.current === "list", fsName || null);
    if (navIdRef.current !== myId) return;

    setSidebarPath(segs.length === 0 ? fsPath : `/${segs.join("/")}`);
    if (!fsPath) return;

    // The tree above is rebuilt from scratch around wherever we just navigated,
    // which knows nothing about folders the user had opened elsewhere. Carry
    // their state over: a folder someone opened stays open until they close it,
    // rather than collapsing the moment they look at something else.
    const keepOpen = (next: TreeNode[], prev: TreeNode[] | null): TreeNode[] => {
      if (!prev) return next;
      const before = new Map(prev.map((n) => [n.path, n]));
      return next.map((n) => {
        const was = before.get(n.path);
        if (!was) return n;
        if (!n.expanded && was.expanded && was.children) {
          return { ...n, expanded: true, children: was.children };
        }
        return n.children ? { ...n, children: keepOpen(n.children, was.children) } : n;
      });
    };

    setTree((prev) => {
      let found = false;
      const swap = (nodes: TreeNode[]): TreeNode[] => nodes.map((n) => {
        if (n.nodeType === "filesystem") {
          if (n.path === fsPath) {
            found = true;
            return { ...n, expanded: true, children: keepOpen(topChildren, n.children) };
          }
          // Another filesystem the user had open is left alone rather than
          // being folded shut behind them.
          return n;
        }
        if (n.children) {
          // Open the way down to whichever filesystem we just moved into. The
          // filesystem node expands itself above, but a collapsed session or
          // data track above it still hides the whole thing — so navigating
          // looked like nothing had happened even though the listing had
          // already changed.
          const wasFound = found;
          const children = swap(n.children);
          const revealed = found && !wasFound;
          return { ...n, children, expanded: revealed ? true : n.expanded };
        }
        return n;
      });
      const next = swap(prev);
      return found ? next : prev;
    });
  }, []);

  const loadDirectory = useCallback(async (imgPath: string, dirPath: string, fsLabel = "", filesystem?: string) => {
    const myId = ++navIdRef.current;
    setError(null);
    setFolderDamage(null);
    const effectiveFs = filesystem !== undefined ? filesystem : activeFilesystem;
    if (filesystem !== undefined) setActiveFilesystem(filesystem);
    try {
      const { entries: result, damage } = await listFolder(
        imgPath, dirPath, effectiveFs || null, forkModeRef.current === "list");
      if (navIdRef.current !== myId) return;
      setFolderDamage(damage);
      const sorted = result.sort((a, b) => {
        if (a.is_dir !== b.is_dir) return a.is_dir ? -1 : 1;
        return a.name.localeCompare(b.name);
      });
      setEntries(sorted);
      setAudioEntries([]);
      setViewMode("filesystem");
      setCurrentPath(dirPath);
      const dirs = sorted.filter((e) => e.is_dir).length;
      const files = sorted.filter((e) => !e.is_dir).length;
      setStatusText(`Folders: ${dirs} · Files: ${files} · ${fsLabel || ""}`);
      syncSidebarTree(imgPath, dirPath, effectiveFs, myId, sorted);
    } catch (e) {
      if (navIdRef.current !== myId) return;
      setError(String(e));
    }
  }, [activeFilesystem, syncSidebarTree]);

  // A track's name from CD-TEXT, or null when the disc carries none. Looked up
  // rather than baked into AudioEntry, since CD-TEXT arrives after the track
  // list is built and there should be one source of truth for the name.
  function cdTextTitle(track: number): string | null {
    const t = cdText?.tracks?.[String(track)]?.title;
    return t && t.trim() ? t.trim() : null;
  }

  function exportTrackTitle(track: number): string | null {
    return audioCd.tagsForTrack(track)?.title.trim() || cdTextTitle(track);
  }

  function trackFileName(track: number): string {
    const num = String(track).padStart(2, "0");
    const title = exportTrackTitle(track);
    return title ? safeFileName(`${num} - ${title}`) : `Track ${num}`;
  }

  function exportAlbumName(): string {
    return audioCd.albumTags?.album.trim() || cdText?.disc.title?.trim()
      || volumeLabel || imageName.replace(/\.[^/.]+$/, "") || "Audio Tracks";
  }

  function buildAudioEntries(tracks: TrackInfo[]): AudioEntry[] {
    return tracks.map((t) => ({
      track_number: t.number,
      name: `Track ${String(t.number).padStart(2, "0")}`,
      start_lba: t.start_lba,
      num_sectors: t.num_sectors,
      size_bytes: t.is_data ? t.num_sectors * 2048 : t.num_sectors * 2352,
      format: t.is_data ? t.mode : "CD Audio",
      is_data: t.is_data,
    }));
  }

  function dirOf(p: string): string {
    const i = Math.max(p.lastIndexOf("/"), p.lastIndexOf("\\"));
    return i >= 0 ? p.slice(0, i) : "";
  }

  // Output path for a converted image. When the destination folder differs from
  // the source folder there's no name collision, so the " (encrypted)/(decrypted)"
  // suffix is dropped; writing back into the same folder keeps the suffix.
  function convOutPath(inPath: string, outDir: string, encrypt: boolean): string {
    const file = inPath.slice(Math.max(inPath.lastIndexOf("/"), inPath.lastIndexOf("\\")) + 1);
    const dot = file.lastIndexOf(".");
    const stem = dot >= 0 ? file.slice(0, dot) : file;
    const ext = dot >= 0 ? file.slice(dot) : "";
    const out = outDir.replace(/[/\\]+$/, "");
    const sep = out.includes("\\") || inPath.includes("\\") ? "\\" : "/";
    const suffix = out === dirOf(inPath) ? (encrypt ? " (encrypted)" : " (decrypted)") : "";
    return `${out}${sep}${stem}${suffix}${ext}`;
  }

  // Build conversion jobs for the given images + keys, writing to `outDir`.
  // Currently handles PS3 ISOs (.iso + .ird/.dkey/.key); other key-based formats
  // (Wii U, etc.) plug in by detecting their type and setting `kind` below.
  async function buildConversionJobs(imgPaths: string[], keyPaths: string[], outDir: string): Promise<ConvJob[]> {
    const jobs: ConvJob[] = [];
    for (const img of imgPaths) {
      const name = img.split(/[/\\]/).pop() ?? img;
      const stem = name.replace(/\.[^.]*$/, "").toLowerCase();
      const matchedKey = keyPaths.find((k) => {
        const kn = (k.split(/[/\\]/).pop() ?? "").replace(/\.[^.]*$/, "").toLowerCase();
        return kn === stem;
      }) ?? (keyPaths.length === 1 && imgPaths.length === 1 ? keyPaths[0] : undefined);
      const base: ConvJob = { kind: "ps3", inPath: img, outPath: "", keyPath: "", encrypt: false, name, status: "pending", done: 0, total: 0 };

      // PS3 detection. Future: branch on extension/probe to detect Wii U etc.
      let info: Ps3IsoInfo;
      try {
        info = await invoke<Ps3IsoInfo>("ps3_iso_info", { path: img });
      } catch (e) {
        jobs.push({ ...base, status: "error", error: String(e) });
        continue;
      }
      if (!info.is_ps3) { jobs.push({ ...base, status: "error", error: "Not a supported encrypted image" }); continue; }
      const keyPath = matchedKey ?? info.key_path ?? "";
      if (!keyPath) { jobs.push({ ...base, status: "error", error: "No matching .ird/.key/.dkey found" }); continue; }
      const encrypt = !info.encrypted;
      jobs.push({ ...base, keyPath, encrypt, outPath: convOutPath(img, outDir, encrypt) });
    }
    return jobs;
  }

  const fmtBytes = (n: number) =>
    n >= 1e9 ? `${(n / 1e9).toFixed(1)} GB` : n >= 1e6 ? `${(n / 1e6).toFixed(0)} MB` : `${n} B`;

  const batchLogLine = (text: string) =>
    setBatchLog((prev) => [...prev, `${new Date().toLocaleTimeString()}  ${text}`]);

  // Everything that could go wrong is decided here, before any work starts.
  async function scanBatch(
    srcs = batchSrcs, out = batchOut, keys = batchKeys,
    recursive = batchRecursive, conflict = batchConflict, target = batchTarget,
  ) {
    const request = ++batchScanRef.current;
    batchReadyPlanRef.current = null;
    setBatchPlan(null);
    setBatchError(null);
    setBatchScanning(srcs.length > 0 && !!out);
    if (srcs.length === 0 || !out) return;
    try {
      const plan = await invoke<BatchPlan>("plan_batch_conversion", {
        sources: srcs, output: out, keysFolder: keys || null, recursive, onConflict: conflict, target,
      });
      if (request !== batchScanRef.current) return;
      batchReadyPlanRef.current = plan;
      setBatchPlan(plan);
    } catch (e) {
      if (request !== batchScanRef.current) return;
      setBatchPlan(null);
      setBatchError(String(e));
    } finally {
      if (request === batchScanRef.current) setBatchScanning(false);
    }
  }

  // Put the window back to how it opened, for when you change your mind about a
  // batch. Every folder goes, not just the source — the point is a clean slate,
  // and a remembered output path is exactly the kind of thing that quietly sends
  // the next run somewhere unintended.
  function clearBatch() {
    if (convRunning) return;
    ++batchScanRef.current;
    batchReadyPlanRef.current = null;
    setBatchScanning(false);
    setBatchSrcs([]);
    localStorage.removeItem("batchSrcs");
    for (const [set, key] of [
      [setBatchOut, "batchOut"],
      [setBatchKeys, "batchKeys"],
    ] as const) {
      set("");
      localStorage.removeItem(key);
    }
    setBatchPlan(null);
    setBatchError(null);
    setBatchSummary(null);
    setBatchLog([]);
  }

  // ── Batch Extract ──────────────────────────────────────────────────────────
  //
  // The per-disc work is the same the single-disc "Extract All" button
  // does, driven from the same helpers, so a hybrid disc gets one folder per
  // filesystem here exactly as it does there. What this adds is the loop and the
  // pre-flight around it.

  async function scanBx(
    srcs = bxSrcs, out = bxOut, recursive = bxRecursive,
    conflict = bxConflict, audio = bxAudio,
  ) {
    const request = ++bxScanRef.current;
    bxReadyPlanRef.current = null;
    setBxPlan(null);
    setBxError(null);
    setBxScanning(srcs.length > 0 && !!out);
    if (srcs.length === 0 || !out) return;
    try {
      const plan = await invoke<ExtractPlan>("plan_batch_extraction", {
        sources: srcs, output: out, recursive, onConflict: conflict, take: audio,
      });
      if (request !== bxScanRef.current) return;
      bxReadyPlanRef.current = plan;
      setBxPlan(plan);
    } catch (e) {
      if (request !== bxScanRef.current) return;
      setBxPlan(null);
      setBxError(String(e));
    } finally {
      if (request === bxScanRef.current) setBxScanning(false);
    }
  }

  function addBxSources(paths: string[]) {
    if (bxRunning || paths.length === 0) return;
    const next = [...new Set([...bxSrcs, ...paths])];
    setBxSrcs(next);
    localStorage.setItem("bxSrcs", JSON.stringify(next));
    void scanBx(next, bxOut);
  }

  function removeBxSource(path: string) {
    if (bxRunning) return;
    const next = bxSrcs.filter((p) => p !== path);
    setBxSrcs(next);
    localStorage.setItem("bxSrcs", JSON.stringify(next));
    void scanBx(next, bxOut);
  }

  async function pickBxFolder(which: "src" | "out") {
    // Several folders at once, matching what a drop can carry.
    const picked = await open({ directory: true, multiple: which === "src" });
    if (!picked) return;
    if (which === "src") { addBxSources(Array.isArray(picked) ? picked : [picked]); return; }
    if (typeof picked !== "string") return;
    setBxOut(picked);
    localStorage.setItem("bxOut", picked);
    void scanBx(bxSrcs, picked);
  }

  function clearBx() {
    if (bxRunning) return;
    ++bxScanRef.current;
    bxReadyPlanRef.current = null;
    setBxScanning(false);
    setBxSrcs([]); localStorage.removeItem("bxSrcs");
    setBxOut(""); localStorage.removeItem("bxOut");
    setBxPlan(null);
    setBxError(null);
    setBxSummary(null);
    setBxLog([]);
  }

  async function startBx() {
    if (bxRunning || bxScanning || !bxPlan || bxReadyPlanRef.current !== bxPlan) return;
    const runnable = bxPlan.items.filter((i) => !i.problem);
    if (runnable.length === 0) return;

    const skipped = bxPlan.items.filter((i) => i.problem);
    const log: string[] = [
      `${new Date().toLocaleTimeString()}  Extracting ${runnable.length} of ${bxPlan.items.length}`,
      ...skipped.map((i) => `${i.name} — skipped: ${i.problem}`),
    ];
    setBxLog(log);
    setBxSummary(null);
    bxCancelRef.current = false;
    extractCancelRef.current = false;
    setBxRunning(true);

    // The CD-XA prompt belongs to a single extraction someone is watching. Over
    // a folder it would either interrupt the run or ask about a disc that has no
    // XA files at all, so a batch follows the Settings choice and writes file
    // content when that is still "ask", which is the mode the prompt defaults to.
    const xaMode = bxAudio === "only" ? 0 : (xaDefault === "ask" ? 0 : xaDefault);

    let done = 0;
    let failedAt: string | null = null;
    for (const [n, item] of runnable.entries()) {
      if (bxCancelRef.current) break;
      setBxStatus(`${n + 1} of ${runnable.length}: ${item.name}`);
      try {
        await extractOneDisc(item, xaMode);
        log.push(`${item.name} — extracted to ${item.dest_path.split(/[/\\]/).pop()}`);
        done++;
      } catch (e) {
        const msg = String(e);
        log.push(`${item.name} — ${msg}`);
        // One unreadable disc in a shelf of two hundred must not end the run.
        if (!failedAt && !msg.includes("__cancelled__")) failedAt = item.name;
      }
      setBxLog([...log]);
    }

    setBxRunning(false);
    setBxStatus("");
    const failures = runnable.length - done;
    setBxSummary(
      bxCancelRef.current
        ? { text: `Extraction cancelled: ${done} of ${runnable.length} done`, failed: true }
        : failedAt
          ? { text: `Extraction failed at "${failedAt}"${failures > 1 ? `, plus ${failures - 1} more` : ""}`, failed: true }
          : { text: `Extraction complete: ${done} extracted${skipped.length ? `, ${skipped.length} skipped` : ""}`, failed: false }
    );
    void scanBx();
  }

  // One disc: every distinct filesystem, then its audio tracks. Mirrors
  // dumpContents, minus the sidebar scoping, which has no meaning in a batch.
  async function extractOneDisc(item: ExtractItem, xaMode: number) {
    const targets = bxAudio === "only" ? [] : distinctFilesystems(item.filesystems);
    const trackNumbers = bxAudio === "none" ? [] : item.audio_tracks;

    // Each disc's own CD-TEXT, not the one that happens to be open in the main
    // window. Getting this from component state would name every rip in the
    // batch after whichever disc was loaded when it started.
    let titles: Record<string, CdTextNames> = {};
    if (trackNumbers.length > 0) {
      try {
        const t = await invoke<CdText>("disc_cdtext", {
          imagePath: item.path,
          lastTrack: Math.max(...trackNumbers.filter((n) => n <= 255), 0) || null,
        });
        titles = t?.tracks ?? {};
      } catch { /* no CD-TEXT: plain track numbers below */ }
    }
    const nameFor = (n: number) => {
      const num = String(n).padStart(2, "0");
      const title = titles[String(n)]?.title?.trim();
      return title ? safeFileName(`${num} - ${title}`) : `Track ${num}`;
    };

    const multi = targets.length > 1;
    // Tracks stay clear of the disc's files, except on an audio disc where there
    // are none to collide with. Same rule as the single-disc path.
    const audioDir = targets.length > 0 ? `${item.dest_path}/Audio Tracks` : item.dest_path;

    const report: ExtractReport = { failed: [], failed_count: 0 };
    // Thrown only once the rest of the disc is out, so the batch log and summary
    // count it as a disc that needs attention.
    const checkReport = () => {
      if (report.failed_count === 0) return;
      const shown = report.failed.slice(0, 20).map(f => `${shownName(f.path)}: ${f.error}`).join("; ");
      throw new Error(`Files that could not be extracted: ${report.failed_count} — ${shown}${report.failed_count > 20 ? "; …" : ""}`);
    };
    for (const t of targets) {
      if (bxCancelRef.current) throw new Error("__cancelled__");
      addReport(report, await invoke<ExtractReport | null>("save_directory", {
        imagePath: item.path,
        dirPath: "/",
        destPath: multi ? `${item.dest_path}/${t.name}` : item.dest_path,
        filesystem: t.pass,
        appleDouble: forkModeRef.current === "appledouble",
        xaMode,
      }));
    }
    if (audioFormat === "flac_mp3" && trackNumbers.length > 0) {
      if (bxCancelRef.current) throw new Error("__cancelled__");
      const progress = new Channel<number>(number => setBxStatus(`${item.name} — ${nameFor(number)}`));
      await invoke("save_browse_audio_tracks", { progress, request: {
        cue_path: item.path, directory: audioDir, gap_mode: gapMode, format: audioFormat,
        tracks: trackNumbers.map(number => ({ number, title: titles[String(number)]?.title ?? null })),
      } });
      checkReport();
      return;
    }
    for (const [i, n] of trackNumbers.entries()) {
      if (bxCancelRef.current) throw new Error("__cancelled__");
      setBxStatus(`${item.name} — track ${i + 1} of ${trackNumbers.length}`);
      await invoke("save_audio_track", {
        cuePath: item.path,
        trackNumber: n,
        destPath: `${audioDir}/${nameFor(n)}.${audioFormat}`,
        format: audioFormat,
        gapMode,
      });
    }
    checkReport();
  }

  // Sources are a list now, so both windows can take several folders at once.
  // Stored as JSON because a path can contain anything a separator might be.
  function loadPaths(key: string): string[] {
    try {
      const v = JSON.parse(localStorage.getItem(key) ?? "[]");
      return Array.isArray(v) ? v.filter((p) => typeof p === "string") : [];
    } catch { return []; }
  }

  // Accepts a folder or a single image; the planner handles both.
  // Dropped sources add to the list rather than replacing it, so several
  // folders can be gathered a drag at a time. Duplicates are dropped: the same
  // folder twice would plan its contents twice.
  function addBatchSources(paths: string[]) {
    if (convRunning || paths.length === 0) return;
    const next = [...new Set([...batchSrcs, ...paths])];
    setBatchSrcs(next);
    localStorage.setItem("batchSrcs", JSON.stringify(next));
    void scanBatch(next, batchOut, batchKeys);
  }

  function removeBatchSource(path: string) {
    if (convRunning) return;
    const next = batchSrcs.filter((p) => p !== path);
    setBatchSrcs(next);
    localStorage.setItem("batchSrcs", JSON.stringify(next));
    void scanBatch(next, batchOut, batchKeys);
  }

  async function pickBatchFolder(which: "src" | "out" | "keys") {
    const dir = await open({ directory: true, multiple: false });
    if (typeof dir !== "string") return;
    if (which === "src") { addBatchSources([dir]); return; }
    const setters = { out: setBatchOut, keys: setBatchKeys } as const;
    const storageKey = { out: "batchOut", keys: "batchKeys" } as const;
    setters[which](dir);
    localStorage.setItem(storageKey[which], dir);
    void scanBatch(
      batchSrcs,
      which === "out" ? dir : batchOut,
      which === "keys" ? dir : batchKeys,
    );
  }

  async function startBatch() {
    if (convRunning || batchScanning || !batchPlan || batchReadyPlanRef.current !== batchPlan) return;
    const runnable = batchPlan.items.filter((i) => !i.problem);
    if (runnable.length === 0) return;

    setBatchLog([]);
    setBatchSummary(null);
    const skipped = batchPlan.items.filter((x) => x.problem);
    batchLogLine(`Starting ${runnable.length} of ${batchPlan.items.length}: ${fmtBytes(batchPlan.bytes_needed)} to write`);
    for (const i of skipped) {
      batchLogLine(`${i.name} — skipped: ${i.problem}`);
    }

    const jobs: ConvJob[] = runnable.map((i) => ({
      kind: i.kind, inPath: i.path, outPath: i.out_path, keyPath: i.key_path,
      encrypt: i.encrypt, name: i.name, status: "pending", done: 0, total: 0,
    }));
    const finished = await runConversionJobs(jobs, true);
    const done = finished ?? jobs;
    for (const j of done) {
      batchLogLine(j.status === "done"
        ? `${j.name} — ${j.outPath.split(/[/\\]/).pop()} written`
        : `${j.name} — ${j.error ?? "failed"}`);
    }
    setBatchSummary(summariseBatch(done, skipped.length));
    // The output folder has changed underneath the plan.
    void scanBatch();
  }

  // One line for the whole run. It names the first file that failed, because
  // "something failed" sends you back to the log; the count after it is there
  // so a single named failure is not mistaken for the only one.
  function summariseBatch(jobs: ConvJob[], skipped: number): { text: string; failed: boolean } {
    const cancelled = jobs.filter((j) => j.error === "Cancelled").length;
    const failures = jobs.filter((j) => j.status === "error" && j.error !== "Cancelled");
    const converted = jobs.filter((j) => j.status === "done").length;

    if (failures.length > 0) {
      const more = failures.length > 1 ? `, plus ${failures.length - 1} more` : "";
      return { text: `Batch failed at "${failures[0].name}"${more}`, failed: true };
    }
    if (cancelled > 0) {
      return { text: `Batch cancelled: ${converted} of ${jobs.length} converted`, failed: true };
    }
    const extra = skipped > 0 ? `, ${skipped} skipped` : "";
    return { text: `Batch complete: ${converted} converted${extra}`, failed: false };
  }

  // `conflictsResolved` is set by the batch window, which has already decided
  // what to do about existing files; prompting again per file would undo that.
  async function runConversionJobs(jobs: ConvJob[], conflictsResolved = false): Promise<ConvJob[]> {
    if (jobs.length === 0) return [];
    const results = jobs.map((j) => ({ ...j }));
    convCancelledRef.current = false;
    setConvCancelling(false);
    setConvJobs(jobs);
    setShowConvModal(true);
    setConvRunning(true);
    const onProgress = (e: { payload: { job: number; done: number; total: number } }) => {
      const { job, done, total } = e.payload;
      setConvJobs((prev) => prev.map((j, i) => (i === job ? { ...j, done, total } : j)));
    };
    const unlistenPs3 = await listen<{ job: number; done: number; total: number }>("ps3-progress", onProgress);
    const unlistenWiiu = await listen<{ job: number; done: number; total: number }>("wiiu-progress", onProgress);
    const unlistenConv = await listen<{ job: number; done: number; total: number }>("convert-progress", onProgress);
    for (let i = 0; i < jobs.length; i++) {
      if (jobs[i].status === "error") continue; // pre-flagged (unsupported / no key)
      if (convCancelledRef.current) {
        results[i].status = "error";
        results[i].error = "Cancelled";
        setConvJobs((prev) => prev.map((j, idx) => (idx === i ? { ...j, status: "error", error: "Cancelled" } : j)));
        continue;
      }
      // Prompt before clobbering an existing file; skip just this job if declined.
      if (!conflictsResolved && await invoke<boolean>("path_exists", { path: jobs[i].outPath })) {
        const name = jobs[i].outPath.split(/[/\\]/).pop() ?? jobs[i].outPath;
        const overwrite = await confirm(tr("\"{0}\" already exists. Overwrite it?", name), {
          title: tr("File already exists"),
          kind: "warning",
        });
        if (!overwrite) {
          results[i].status = "error";
          results[i].error = "Skipped (file exists)";
          setConvJobs((prev) => prev.map((j, idx) => (idx === i ? { ...j, status: "error", error: "Skipped (file exists)" } : j)));
          continue;
        }
      }
      setConvJobs((prev) => prev.map((j, idx) => (idx === i ? { ...j, status: "running" } : j)));
      try {
        if (jobs[i].kind === "ps3") {
          await invoke("ps3_convert", {
            inPath: jobs[i].inPath,
            outPath: jobs[i].outPath,
            keyPath: jobs[i].keyPath,
            encrypt: jobs[i].encrypt,
            job: i,
          });
        } else if (jobs[i].kind === "wiiu") {
          await invoke("wiiu_convert", {
            inPath: jobs[i].inPath,
            outPath: jobs[i].outPath,
            job: i,
          });
        } else if (jobs[i].kind in CONVERT_TARGET) {
          await invoke("convert_image", {
            inPath: jobs[i].inPath,
            outPath: jobs[i].outPath,
            target: CONVERT_TARGET[jobs[i].kind],
            overwrite: batchConflict === "overwrite",
            job: i,
          });
        } else if (jobs[i].kind === "wux") {
          await invoke("wiiu_compress_wux", {
            inPath: jobs[i].inPath,
            outPath: jobs[i].outPath,
            job: i,
            verify: jobs[i].verify ?? false,
          });
        }
        results[i].status = "done";
        setConvJobs((prev) => prev.map((j, idx) => (idx === i ? { ...j, status: "done", done: j.total || 1, total: j.total || 1 } : j)));
      } catch (e) {
        const msg = String(e).includes("__cancelled__") ? "Cancelled" : String(e);
        results[i].status = "error";
        results[i].error = msg;
        setConvJobs((prev) => prev.map((j, idx) => (idx === i ? { ...j, status: "error", error: msg } : j)));
      }
    }
    setConvRunning(false);
    unlistenPs3();
    unlistenWiiu();
    unlistenConv();
    return results;
  }

  // Follow the running job down the list. Only the index it moves to matters,
  // so this does not fire on every progress tick.
  const convRunningIndex = convJobs.findIndex((j) => j.status === "running");
  useEffect(() => {
    if (convRunningIndex < 0) return;
    convListRef.current
      ?.querySelector(`[data-job="${convRunningIndex}"]`)
      ?.scrollIntoView({ block: "nearest", behavior: "smooth" });
  }, [convRunningIndex]);

  // Cancel an in-progress conversion: signal the backend (it deletes the
  // partial output), then mark remaining queued jobs as cancelled.
  async function cancelConversion() {
    convCancelledRef.current = true;
    setConvCancelling(true);
    try { await invoke("conv_cancel"); } catch { /* nothing running */ }
  }

  // Run an extraction (save_file / save_directory) behind a simple busy window:
  // shows "Extracting…", briefly flashes "Finished", then auto-closes. No
  // progress bar — folder byte/file totals aren't reliable enough to be useful.
  // Flash "Finished" and dismiss, unless some files failed: that list stays up
  // until it is closed.
  function finishExtraction(report?: ExtractReport | null) {
    setExtractStatus("");
    if (report && report.failed_count > 0) {
      setExtractFailures(report);
      setExtractRunning(false);
      return;
    }
    setExtractDone(true);
    setExtractRunning(false);
    window.setTimeout(() => setShowExtractModal(false), 900);
  }

  function abortExtraction(e: unknown) {
    const msg = String(e);
    if (!msg.includes("__cancelled__")) setError(msg);
    setExtractStatus("");
    setExtractRunning(false);
    setShowExtractModal(false);
  }

  async function runExtraction(
    command: "save_file" | "save_directory" | "save_browse_audio_tracks" | "save_flac_album",
    args: Record<string, unknown>,
    cancellable: boolean,
  ): Promise<boolean> {
    setExtractDone(false);
    setExtractFailures(null);
    setExtractCancelling(false);
    setExtractCancellable(cancellable);
    setExtractStatus("");
    setShowExtractModal(true);
    setExtractRunning(true);
    extractCancelRef.current = false;
    try {
      const result = await invoke(command, args);
      finishExtraction(command === "save_directory" ? result as ExtractReport | null : null);
      return true;
    } catch (e) {
      abortExtraction(e);
      return false;
    }
  }

  async function cancelExtraction() {
    setExtractCancelling(true);
    extractCancelRef.current = true;
    try { await invoke("extract_cancel"); } catch { /* nothing running */ }
  }

  // Save every ticked entry into one destination folder.
  async function saveSelected() {
    if (!imagePath || selected.size === 0) return;
    const items = entries.filter((e) => selected.has(e.name));
    const base = defaultDownloadPath
      || await open({ directory: true, title: tr("Choose destination (items: {0})", items.length) }) as string | null;
    if (!base) return;

    // A selection can mix plain files, XA files and whole folders, so total the
    // CD-XA files across all of it and ask once for the batch rather than per item.
    let xaCount = 0;
    for (const entry of items) {
      const { path: entryPath, filesystem } = entryTarget(entry);
      xaCount += entry.is_dir
        ? await countXaIn(entryPath, filesystem)
        : (entry.is_xa ? 1 : 0);
    }
    withXaChoice(xaCount, (xaMode) => runSelected(items, base, xaMode));
  }

  async function runSelected(items: DiscEntry[], base: string, xaMode: number) {
    setExtractDone(false);
    setExtractFailures(null);
    setExtractCancelling(false);
    setExtractCancellable(true);
    setShowExtractModal(true);
    setExtractRunning(true);
    extractCancelRef.current = false;
    const report: ExtractReport = { failed: [], failed_count: 0 };
    try {
      for (const entry of items) {
        if (extractCancelRef.current) break;
        const { path: entryPath, filesystem } = entryTarget(entry);
        const args = { imagePath, filesystem, appleDouble: forkModeRef.current === "appledouble", xaMode };
        if (entry.is_dir) {
          addReport(report, await invoke<ExtractReport | null>("save_directory", { ...args, dirPath: entryPath, destPath: `${base}/${hostName(entry.name)}` }));
        } else {
          try {
            await invoke("save_file", { ...args, filePath: entryPath, destPath: `${base}/${hostName(entry.name)}` });
          } catch (e) {
            // A failing destination would fail every remaining file as well.
            if (/__cancelled__|^Cannot write output: /.test(String(e))) throw e;
            addReport(report, { failed: [{ path: entryPath, error: String(e) }], failed_count: 1 });
          }
        }
      }
      if (extractCancelRef.current) {
        setShowExtractModal(false);
      } else {
        finishExtraction(report);
        setSelected(new Set());
      }
    } catch (e) {
      const msg = String(e);
      if (!msg.includes("__cancelled__")) setError(msg);
      setShowExtractModal(false);
    } finally {
      setExtractRunning(false);
    }
  }

  // Dropped image(s) + key(s): prompt for an output folder, then convert.
  async function startConversionDrop(imgPaths: string[], keyPaths: string[]) {
    const outDir = await open({ directory: true, title: tr("Select output folder for converted image(s)") });
    if (!outDir || typeof outDir !== "string") return;
    const jobs = await buildConversionJobs(imgPaths, keyPaths, outDir);
    await runConversionJobs(jobs);
  }

  // In-app button: convert the open PS3 ISO. Prompts for an output folder;
  // writing into the source folder keeps the " (encrypted)/(decrypted)" suffix,
  // a different folder drops it (handled by convOutPath).
  async function convertCurrentPs3() {
    if (!imagePath || !ps3Info?.is_ps3 || !ps3Info.has_key) return;
    const outDir = await open({
      directory: true,
      defaultPath: dirOf(imagePath),
      title: tr("Select output folder for converted image"),
    });
    if (!outDir || typeof outDir !== "string") return;
    const jobs = await buildConversionJobs([imagePath], [], outDir);
    await runConversionJobs(jobs);
  }

  // In-app menu: repackage the open Wii U disc image into a raw .wud or .iso
  // (byte-identical; extension only). Encryption state is preserved — no key
  // needed. Prompts for an output folder; writes "<stem>.<ext>" there. The
  // overwrite prompt in runConversionJobs guards a same-name collision.
  async function convertCurrentWiiu(targetExt: "wud" | "iso") {
    setWiiuMenuOpen(false);
    if (!imagePath || !wiiuConvInfo?.is_wiiu) return;
    const outDir = await open({
      directory: true,
      defaultPath: dirOf(imagePath),
      title: tr("Select output folder for converted image"),
    });
    if (!outDir || typeof outDir !== "string") return;
    const name = imagePath.split(/[/\\]/).pop() ?? imagePath;
    const stem = name.replace(/\.[^.]*$/, "");
    const sep = outDir.includes("\\") || imagePath.includes("\\") ? "\\" : "/";
    const outPath = `${outDir}${sep}${stem}.${targetExt}`;
    const job: ConvJob = {
      kind: "wiiu", inPath: imagePath, outPath, keyPath: "", encrypt: false,
      name, status: "pending", done: 0, total: 0,
    };
    await runConversionJobs([job]);
  }

  // In-app menu: compress the open raw Wii U image (.wud/.iso) into a
  // deduplicated .wux. Encryption state is preserved — no key needed. Prompts
  // for an output folder; writes "<stem>.wux" there.
  async function convertCurrentWiiuWux() {
    setWiiuMenuOpen(false);
    if (!imagePath || !wiiuConvInfo?.is_raw) return;
    const outDir = await open({
      directory: true,
      defaultPath: dirOf(imagePath),
      title: tr("Select output folder for compressed image"),
    });
    if (!outDir || typeof outDir !== "string") return;
    const name = imagePath.split(/[/\\]/).pop() ?? imagePath;
    const stem = name.replace(/\.[^.]*$/, "");
    const sep = outDir.includes("\\") || imagePath.includes("\\") ? "\\" : "/";
    const outPath = `${outDir}${sep}${stem}.wux`;
    const job: ConvJob = {
      kind: "wux", inPath: imagePath, outPath, keyPath: "", encrypt: false,
      name, status: "pending", done: 0, total: 0, verify: wuxVerify,
    };
    await runConversionJobs([job]);
  }

  async function openImageAtPath(path: string) {
    const selection = ++physicalDriveSelection.current;
    navIdRef.current++; // a folder still loading belongs to the previous disc
    setShowSettings(false);
    setWorkspaceMode("browse");
    // A track .bin that belongs to a cue sheet: open the cue instead, so the
    // whole disc (every track) loads no matter which track file was picked.
    if (path.toLowerCase().endsWith(".bin")) {
      const cue = await invoke<string | null>("find_cue_for_bin", { binPath: path }).catch(() => null);
      if (cue) path = cue;
    }
    if (physicalDriveSelection.current !== selection) return;
    const name = path.split(/[/\\]/).pop() ?? path;
    setActiveFilesystem("");
    setImagePath(path);
    setSourceImagePath(path);
    setDiscDetection(null);
    setImageName(name);
    setError(null);
    const lowerName = name.toLowerCase();
    if ((lowerName.endsWith(".wux") || lowerName.endsWith(".wud")) && !wiiuKeyPath) {
      setWarn("No Wii U common key set — encrypted disc content will not be accessible. Add your key file in Settings (⚙).");
    } else {
      setWarn(null);
    }
    setEmptyDriveName(null);
    setMountedDevice(null);
    setPhysicalDiscActive(false);

    setPs3Info(null);
    if (lowerName.endsWith(".iso")) {
      invoke<Ps3IsoInfo>("ps3_iso_info", { path }).then((info) => {
        if (info.is_ps3) setPs3Info(info);
      }).catch(() => {});
    }

    setWiiuConvInfo(null);
    setWiiuMenuOpen(false);
    if (lowerName.endsWith(".wux") || lowerName.endsWith(".wud") || lowerName.endsWith(".iso")) {
      invoke<WiiuConvInfo>("wiiu_conv_info", { path }).then((info) => {
        if (info.is_wiiu) setWiiuConvInfo(info);
      }).catch(() => {});
    }

    const lowerPath = path.toLowerCase();
    const isCue = lowerPath.endsWith(".cue");
    const isMds = lowerPath.endsWith(".mds");
    const isGdi = lowerPath.endsWith(".gdi");
    const isCdi = lowerPath.endsWith(".cdi");

    if (isCue || isMds || isGdi || isCdi) {
      const [tracks, filesystems] = await Promise.all([
        isGdi
          ? invoke<TrackInfo[]>("get_gdi_tracks", { gdiPath: path })
          : isMds
            ? invoke<TrackInfo[]>("get_mds_tracks", { mdsPath: path })
            : isCdi
              ? invoke<TrackInfo[]>("get_cdi_tracks", { cdiPath: path })
              : invoke<TrackInfo[]>("get_cue_tracks", { cuePath: path }),
        invoke<string[]>("get_disc_filesystems", { imagePath: path }).catch(() => ["ISO 9660"]),
      ]);
      if (physicalDriveSelection.current !== selection) return;
      setCueTracks(tracks);
      setDiscDetection({ imagePath: path, filesystems });
      setSidebarPath("__root");

      const sessions = [...new Set(tracks.map((t) => t.session))].sort((a, b) => a - b);
      const multiSession = sessions.length > 1;

      const makeFsChildren = (track: number): TreeNode[] =>
        trackFilesystems(filesystems, track).map((fs) => ({
          name: fs,
          path: `__fs_${fs.toLowerCase().replace(/ /g, "_")}`,
          nodeType: "filesystem" as NodeType,
          children: null,
          expanded: false,
        }));

      const makeTrackNode = (t: TrackInfo): TreeNode => t.is_data
        ? {
            name: t.mode === "CDI/PREGAP"
              ? `Track ${String(t.number).padStart(2, "0")} Pregap — CD-i`
              : `Track ${String(t.number).padStart(2, "0")} — ${t.mode}`,
            path: `__track_${t.number}`,
            nodeType: "data_track",
            children: makeFsChildren(t.number),
            expanded: true,
          }
        : {
            name: `Track ${String(t.number).padStart(2, "0")} — ${t.mode}`,
            path: `__audio_${t.number}`,
            nodeType: "audio_track",
            children: null,
            expanded: false,
          };

      const trackNodes: TreeNode[] = multiSession
        ? sessions.map((s): TreeNode => {
            const sessionTracks = tracks.filter((t) => t.session === s);
            const hasData = sessionTracks.some((t) => t.is_data);
            return {
              name: `Session ${s} — ${hasData ? "Data" : "Audio"}`,
              path: `__session_${s}`,
              nodeType: "session",
              children: sessionTracks.map(makeTrackNode),
              expanded: true,
            };
          })
        : tracks.map(makeTrackNode);

      const rootNode: TreeNode = {
        name, path: "__root", nodeType: "root", children: trackNodes, expanded: true,
      };
      setTree([rootNode]);

      // A disc with audio stays on the track list, because the tracks are the
      // point and picking one of several data partitions for someone would be a
      // guess. With no audio there is nothing to stay for, so open the first
      // browsable filesystem — the same landing the non-track formats get.
      // Note `audio` holds every track: a data-only cue has entries here too, so
      // the audio count is what decides, not the length.
      const audio = buildAudioEntries(tracks);
      const audioCount = audio.filter((e) => !e.is_data).length;
      if (audioCount > 0) {
        navIdRef.current++;
        setAudioEntries(audio);
        setEntries([]);
        setViewMode("audio");
        setStatusText(`Audio tracks: ${audioCount} · Data tracks: ${audio.length - audioCount}`);
      } else {
        const firstFs = firstBrowsableFs(filesystems);
        if (firstFs) {
          setSidebarPath(`__fs_${firstFs.toLowerCase().replace(/ /g, "_")}`);
          await loadDirectory(path, "/", firstFs, firstFs);
        } else {
          await loadDirectory(path, "/");
        }
      }
    } else {
      setCueTracks([]);
      setSidebarPath("/");

      const filesystems = await invoke<string[]>("get_disc_filesystems", { imagePath: path }).catch(() => ["ISO 9660"]);
      if (physicalDriveSelection.current !== selection) return;
      setDiscDetection({ imagePath: path, filesystems });
      const makeFsNode = (fs: string): TreeNode => ({
        name: fs,
        path: `__fs_${fs.toLowerCase().replace(/ /g, "_")}`,
        nodeType: "filesystem" as NodeType,
        children: null,
        expanded: false,
      });

      const fsChildren = filesystems.map(makeFsNode);
      const rootNode: TreeNode = { name, path: "__root", nodeType: "root", children: fsChildren, expanded: true };
      setTree([rootNode]);
      if (filesystems.length === 0) {
        setSidebarPath("__root");
        setEntries([]);
        setViewMode("filesystem");
        setStatusText("No browsable filesystem");
        setWarn(lowerName.endsWith(".toc")
          ? "This TOC is track metadata only. Open its companion CUE, SCRAM, or sector-data image to browse files."
          : "This file is empty or has no browsable filesystem.");
        return;
      }
      const firstFs = firstBrowsableFs(filesystems) || "ISO 9660";
      const firstFsPath = `__fs_${firstFs.toLowerCase().replace(/ /g, "_")}`;
      setSidebarPath(firstFsPath);
      // loadDirectory's syncSidebarTree expands the first filesystem node with
      // its folder tree.
      await loadDirectory(path, "/", firstFs, firstFs);
    }
  }

  async function openImage() {
    const selected = await open({
      filters: [{ name: tr("Disc Images"), extensions: ["iso", "img", "bin", "fatx", "chd", "cue", "mds", "mdx", "nrg", "ccd", "cdi", "gdi", "toc", "b5t", "b6t", "bwt", "c2d", "pdi", "gi", "daa", "cso", "ciso", "zso", "ecm", "wbfs", "wux", "wud", "gcz", "wua", "rvz", "wia", "zip", "tar", "tgz", "tbz", "txz", "nds", "srl", "cab", "vpk", "scram", "sdram", "sbram", "aaruf", "dicf", "cif", "uif", "skeleton", "zst", "raw"] }],
    });
    if (!selected) return;
    await openImageAtPath(selected as string);
  }

  async function handleDrop(dropped: string[]) {
    const isos = dropped.filter((p) => p.toLowerCase().endsWith(".iso"));
    const keys = dropped.filter((p) => /\.(key|dkey|ird)$/i.test(p));
    // PS3 image + key dropped together → convert (decrypt/encrypt) instead of browse.
    if (isos.length > 0 && keys.length > 0) {
      await startConversionDrop(isos, keys);
      return;
    }

    // Wii U batch: .wux/.wud by extension, plus any .iso that is actually a Wii U
    // disc (content-sniffed). 2+ Wii U files → prompt once for target + folder.
    const wiiuExt = dropped.filter((p) => /\.(wux|wud)$/i.test(p));
    let wiiuIso: string[] = [];
    if (isos.length > 0) {
      const checks = await Promise.all(
        isos.map(async (p) => {
          try {
            const info = await invoke<WiiuConvInfo>("wiiu_conv_info", { path: p });
            return info.is_wiiu ? p : null;
          } catch {
            return null;
          }
        })
      );
      wiiuIso = checks.filter((p): p is string => p !== null);
    }
    const wiiuFiles = [...wiiuExt, ...wiiuIso];
    if (wiiuFiles.length >= 2) {
      setWiiuBatchVerify(false);
      setWiiuBatchPaths(wiiuFiles);
      return;
    }

    const supported = ["iso", "img", "chd", "cue", "mds", "mdx", "nrg", "ccd", "cdi", "gdi", "toc", "b5t", "b6t", "bwt", "c2d", "pdi", "gi", "daa", "cso", "ciso", "zso", "ecm", "wbfs", "wux", "wud", "gcz", "wua", "rvz", "wia", "zip", "tar", "tgz", "tbz", "txz", "tar.gz", "tar.bz2", "tar.xz", "tar.zst", "nds", "srl", "cab", "vpk", "scram", "sdram", "sbram", "aaruf", "dicf", "cif", "uif", "skeleton", "skeleton.zst", "iso.zst", "img.zst"];
    const path = dropped.find((p) =>
      supported.some((ext) => p.toLowerCase().endsWith(`.${ext}`))
    );
    if (path) {
      setMissingCueNotice(false);
      await openImageAtPath(path);
    } else {
      // Prefer a dropped descriptor; otherwise resolve any single BIN track to
      // its whole disc. Never open a bare track when a dropped BIN has no CUE.
      const bin = dropped.find(p => /\.bin$/i.test(p));
      if (!bin) return;
      try {
        const cue = await invoke<string | null>("find_cue_for_bin", { binPath: bin });
        setMissingCueNotice(!cue);
        if (cue) await openImageAtPath(cue);
      } catch (e) {
        setError(String(e));
      }
    }
  }

  // After the user picks a target format in the batch modal: prompt for an output
  // folder, then queue every dropped Wii U image as a conversion job.
  async function runWiiuBatch(target: "wud" | "iso" | "wux") {
    const paths = wiiuBatchPaths ?? [];
    const verify = wiiuBatchVerify;
    setWiiuBatchPaths(null);
    if (paths.length === 0) return;
    const outDir = await open({
      directory: true,
      defaultPath: dirOf(paths[0]),
      title: tr("Select output folder for converted image(s)"),
    });
    if (!outDir || typeof outDir !== "string") return;

    const sepFor = (p: string) =>
      outDir.includes("\\") || p.includes("\\") ? "\\" : "/";
    const jobs: ConvJob[] = [];
    for (const p of paths) {
      const name = p.split(/[/\\]/).pop() ?? p;
      // Compressing to .wux only makes sense from a raw source; skip .wux inputs.
      if (target === "wux" && /\.wux$/i.test(p)) {
        jobs.push({ kind: "wux", inPath: p, outPath: "", keyPath: "", encrypt: false, name, status: "error", done: 0, total: 0, error: "Already compressed (.wux)" });
        continue;
      }
      const stem = name.replace(/\.[^.]*$/, "");
      const outPath = `${outDir}${sepFor(p)}${stem}.${target}`;
      jobs.push({
        kind: target === "wux" ? "wux" : "wiiu",
        inPath: p, outPath, keyPath: "", encrypt: false,
        name, status: "pending", done: 0, total: 0,
        ...(target === "wux" ? { verify } : {}),
      });
    }
    await runConversionJobs(jobs);
  }

  useEffect(() => { showBatchRef.current = showBatch; }, [showBatch]);
  useEffect(() => { showBxRef.current = showBatchExtract; }, [showBatchExtract]);

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    if (IS_SECTOR_VIEW_WINDOW) return;
    getCurrentWebview().onDragDropEvent((event) => {
      // With a batch window open a drop means "use this as the source", not
      // "open this image": the window in front is what the gesture is aimed at.
      const toBatch = showBatchRef.current;
      const toBx = showBxRef.current;
      if (event.payload.type === "drop") {
        setIsDragOver(false);
        setBatchDragOver(false);
        if (toBx) addBxSources(event.payload.paths);
        else if (toBatch) addBatchSources(event.payload.paths);
        else handleDrop(event.payload.paths);
      } else if (event.payload.type === "leave") {
        setIsDragOver(false);
        setBatchDragOver(false);
      } else if (toBatch || toBx) {
        setBatchDragOver(true);
      } else {
        setIsDragOver(true);
      }
    }).then((fn) => { unlisten = fn; });
    return () => { unlisten?.(); };
  }, []);

  async function mountImage() {
    if (!sourceImagePath || !mountLabel || mounting) return;
    const selection = physicalDriveSelection.current;
    setMounting(true);
    try {
      const result = await invoke<MountResult>("mount_disc_image", { imagePath: sourceImagePath });
      if (physicalDriveSelection.current !== selection) {
        await invoke("unmount_disc_image", { device: result.device });
        return;
      }
      setMountedDevice(result.device);
      setError(null);
    } catch (e) {
      if (physicalDriveSelection.current === selection) setError(String(e));
    } finally {
      setMounting(false);
    }
  }

  async function unmountImage() {
    if (!mountedDevice) return;
    const selection = physicalDriveSelection.current;
    try {
      await invoke("unmount_disc_image", { device: mountedDevice });
      setMountedDevice(current => current === mountedDevice ? null : current);
      if (physicalDriveSelection.current === selection) setError(null);
    } catch (e) {
      if (physicalDriveSelection.current === selection) setError(String(e));
    }
  }

  function ejectImage() {
    physicalDriveSelection.current++;
    setSourceImagePath(null);
    setImagePath(null);
    setImageName("");
    setEntries([]);
    setAudioEntries([]);
    setTree([]);
    setCueTracks([]);
    setDiscDetection(null);
    setCdText(null);
    setActiveFilesystem("");
    setSidebarPath("");
    setError(null);
    setWarn(null);
    setStatusText("No disc loaded");
    setViewMode("filesystem");
    setPs3Info(null);
    setWiiuConvInfo(null);
    setWiiuMenuOpen(false);
  }

  function isCdemuEmulatable(path: string): boolean {
    const lower = path.toLowerCase();
    return [".iso", ".img", ".cue", ".mds", ".mdx", ".nrg", ".ccd", ".cdi",
            ".gdi", ".toc", ".b5t", ".b6t", ".bwt", ".c2d", ".pdi", ".gi", ".daa"]
      .some(ext => lower.endsWith(ext));
  }

  async function emulateDrive() {
    if (!sourceImagePath) return;
    setEmulating(true);
    try {
      const drive = await invoke<EmulatedDrive>("emulate_drive", { imagePath: sourceImagePath });
      setEmulatedDrives(prev => [...prev, drive]);
      setError(null);
    } catch (e) {
      setError(String(e));
    } finally {
      setEmulating(false);
    }
  }

  async function ejectEmulatedDrive(slot: string) {
    try {
      await invoke("eject_emulated_drive", { slot });
      setEmulatedDrives(prev => prev.filter(d => d.slot !== slot));
    } catch (e) {
      setError(String(e));
    }
  }

  function closePhysicalDiscView() {
    physicalDriveSelection.current++;
    navIdRef.current++;
    setBrowseDrive(null);
    setPhysicalDiscActive(false);
    setImagePath(null);
    setImageName("");
    setEntries([]);
    setAudioEntries([]);
    setTree([]);
    setCueTracks([]);
    setDiscDetection(null);
    setCdText(null);
    setActiveFilesystem("");
    setSidebarPath("");
    setError(null);
    setStatusText("No disc loaded");
    setViewMode("filesystem");
  }

  async function ejectDisc() {
    if (!imagePath) return;
    try {
      await invoke("eject_disc", { path: imagePath });
    } catch (e) {
      setError(String(e));
    }
    closePhysicalDiscView();
  }

  async function browseDisc() {
    if (dump.running) return;
    setWorkspaceMode("browse");
    if (!dumpSelectedDrive?.has_disc) {
      closePhysicalDiscView();
      setEmptyDriveName(null);
      setSourceImagePath(null);
      return;
    }
    // A running dump owns its drive. Switching views must not read from it.
    if (!dumpSelectedDrive || dump.isDriveReserved(dumpSelectedDrive.raw_device_path)) return;
    if (physicalDiscActive && browseDrive?.raw_device_path === dumpSelectedDrive.raw_device_path) return;
    await selectDrive(dumpSelectedDrive);
  }

  async function selectDrive(drive: DriveInfo) {
    if (dump.isDriveReserved(drive.raw_device_path)) {
      setError("This drive is reserved by the running dump. You can browse an image file instead.");
      return;
    }
    const selection = ++physicalDriveSelection.current;
    navIdRef.current++;
    closePlayer();
    setBrowseDrive(drive);
    setError(null);
    setWarn(null);
    setCueTracks([]);
    setDiscDetection(null);
    setActiveFilesystem("");
    setEntries([]);
    setAudioEntries([]);

    if (!drive.has_disc) {
      setViewMode("empty-drive");
      setEmptyDriveName(drive.name);
      setSourceImagePath(null);
      setImagePath(null);
      setImageName("");
      setTree([]);
      setStatusText("No disc loaded");
      setPhysicalDiscActive(false);
      return;
    }

    const name = drive.volume_name || drive.name;
    setSourceImagePath(null);
    setPhysicalDiscActive(true);
    setImagePath(drive.device_path);
    setImageName(name);
    setEmptyDriveName(null);
    setViewMode("filesystem");
    setCurrentPath("/");
    setSidebarPath("/");

    const rootNode: TreeNode = { name, path: "/", nodeType: "root", children: null, expanded: false };
    setTree([rootNode]);
    await loadDirectory(drive.device_path, "/", "", "");
    if (physicalDriveSelection.current !== selection) return;

    try {
      const { entries: result } = await listFolder(drive.device_path, "/", null, forkModeRef.current === "list");
      if (physicalDriveSelection.current !== selection) return;
      const subDirs = result
        .filter((e) => e.is_dir)
        .map((e): TreeNode => ({
          name: e.name, path: `/${e.name}`, nodeType: "dir", children: null, expanded: false,
        }));
      setTree([{ ...rootNode, expanded: true, children: subDirs }]);
    } catch {
      // Tree build failed; directory already loaded above
    }
  }

  // Rip every audio track into `dir`, assuming the extract modal is already up.
  // Returns false if it was cancelled or failed, having reported the failure.
  async function ripAudioTracks(tracks: TrackInfo[], dir: string, cuePath = imagePath): Promise<boolean> {
    for (let i = 0; i < tracks.length; i++) {
      if (extractCancelRef.current) return false;
      const t = tracks[i];
      const name = trackFileName(t.number);
      setExtractStatus(`${name} — ${i + 1} of ${tracks.length}`);
      try {
        const tags = cuePath === imagePath ? audioCd.tagsForTrack(t.number) : null;
        await invoke(tags ? "save_tagged_audio_track" : "save_audio_track", {
          cuePath,
          ...(tags ? { tags } : {}),
          trackNumber: t.number,
          destPath: `${dir}/${name}.${audioFormat}`,
          format: audioFormat,
          gapMode,
        });
      } catch (e) {
        abortExtraction(e);
        return false;
      }
    }
    return true;
  }

  // "Everything on the disc": every distinct filesystem, plus every audio track.
  // A mixed-mode or Enhanced CD has both, and extracting only the files silently
  // loses the music.
  //
  // Scope follows the sidebar. Inside a filesystem — its own node, or any folder
  // within it — only that filesystem is extracted, because that is what the user
  // pointed at. At the disc, session or track level the whole disc is taken.
  //
  // `track` is that data track's own download button: the row is asking for the
  // files on that track, not for another session's or the disc's music as well.
  async function dumpContents(opts: { track?: number } = {}) {
    if (!imagePath) return;
    const { track } = opts;

    const inFilesystem = sidebarPath.startsWith("__fs_") || sidebarPath.startsWith("/");
    const scoped = inFilesystem && activeFilesystem
      ? [scopedTarget(activeFilesystem, discFilesystems)]
      : null;
    const targets = track !== undefined ? distinctFilesystems(trackFilesystems(discFilesystems, track))
      : scoped ?? distinctFilesystems(discFilesystems);
    // Audio extraction uses image tracks at disc scope.
    const audioTracks = physicalDiscActive || scoped || track !== undefined ? [] : cueTracks.filter((t) => !t.is_data);

    // Nothing to walk and nothing to rip: say so rather than opening a progress
    // window that flashes "Finished" over an empty folder.
    if (targets.length === 0 && audioTracks.length === 0) {
      setError("This image has no browsable filesystem and no audio tracks to extract.");
      return;
    }

    const destPath = await open({ directory: true, title: tr("Choose destination for disc contents") });
    if (!destPath) return;
    // Prefer the disc's own label so extracted files land in a folder named after
    // the disc rather than after whatever the image file happens to be called.
    // A track is named after its own volume, not the one last browsed.
    const label = track !== undefined && targets[0]
      ? await invoke<string>("disc_volume_label", { imagePath, filesystem: targets[0].pass }).catch(() => "")
      : volumeLabel;
    const volName = hostName(label ?? "") || hostName((tree[0]?.name ?? imageName).replace(/\.[^/.]+$/, "")) || "disc";
    const discDir = `${destPath}/${volName}`;

    // One filesystem keeps the flat layout; several would collide, so each gets
    // its own folder. Tracks stay clear of the disc's files, except on an audio
    // disc where there are none to collide with.
    // A track of a disc with several volumes does too, matching where the whole
    // disc would put it, so one never lands inside another.
    const multi = targets.length > 1 || (track !== undefined && discFilesystems.some((fs) => viewTrack(fs) !== null));
    const audioDir = targets.length > 0 ? `${discDir}/Audio Tracks` : discDir;

    const run = async (xaMode: number) => {
      extractCancelRef.current = false;
      const report: ExtractReport = { failed: [], failed_count: 0 };
      setExtractDone(false);
      setExtractFailures(null);
      setExtractCancelling(false);
      setExtractCancellable(true);
      setExtractStatus("");
      setShowExtractModal(true);
      setExtractRunning(true);

      for (const t of targets) {
        if (extractCancelRef.current) { abortExtraction("__cancelled__"); return; }
        if (multi) setExtractStatus(t.name);
        try {
          addReport(report, await invoke<ExtractReport | null>("save_directory", {
            imagePath,
            dirPath: "/",
            destPath: multi ? `${discDir}/${t.name}` : discDir,
            filesystem: t.pass,
            appleDouble: forkModeRef.current === "appledouble",
            xaMode,
          }));
        } catch (e) { abortExtraction(e); return; }
      }

      if (audioTracks.length > 0) {
        try {
          if (extractCancelRef.current) { abortExtraction("__cancelled__"); return; }
          if (audioCd.albumTags || audioFormat === "flac_mp3") {
            const progress = new Channel<number>(number => setExtractStatus(trackFileName(number)));
            await invoke("save_browse_audio_tracks", { progress, request: {
              cue_path: imagePath, directory: destPath, gap_mode: gapMode, format: audioFormat,
              album_name: exportAlbumName(), tags: audioCd.albumTags,
              tracks: audioTracks.map(track => ({ number: track.number, title: exportTrackTitle(track.number) })),
            } });
          } else if (!(await ripAudioTracks(audioTracks, audioDir))) {
            if (extractCancelRef.current) abortExtraction("__cancelled__");
            return;
          }
        } catch (e) { abortExtraction(e); return; }
      }
      finishExtraction(report);
    };

    withXaChoice(await countXaIn("/", targets[0]?.pass ?? null), run);
  }


  async function handleTreeToggle(nodePath: string, fs?: string) {
    if (!imagePath) return;
    // Captured so the nested async helpers below keep the narrowed type.
    const imgPath = imagePath;

    if (nodePath.startsWith("__track_")) {
      function toggleExpanded(nodes: TreeNode[]): TreeNode[] {
        return nodes.map((n) => {
          if (n.path === nodePath) return { ...n, expanded: !n.expanded };
          if (n.children) return { ...n, children: toggleExpanded(n.children) };
          return n;
        });
      }
      setTree(toggleExpanded(tree));
      return;
    }

    if (nodePath.startsWith("__fs_")) {
      function toggleFs(nodes: TreeNode[]): TreeNode[] {
        return nodes.map((n) => {
          if (n.path === nodePath) return { ...n, expanded: !n.expanded };
          if (n.children) return { ...n, children: toggleFs(n.children) };
          return n;
        });
      }
      setTree(toggleFs(tree));
      return;
    }

    if (nodePath.startsWith("__")) return;

    async function expandNode(nodes: TreeNode[]): Promise<TreeNode[]> {
      return Promise.all(nodes.map(async (node) => {
        // Path alone is ambiguous on a hybrid disc: /MUSIC exists in HFS, ISO
        // 9660 and Joliet, and toggling one used to toggle all three.
        if (node.path !== nodePath || node.fs !== fs) {
          return { ...node, children: node.children ? await expandNode(node.children) : null };
        }
        if (node.expanded) return { ...node, expanded: false };
        let children = node.children;
        if (children === null) {
          // Name the filesystem: on a hybrid disc the same path can exist in one
          // and not the other, and an unnamed listing takes whichever detects first.
          const nodeFs = node.fs ?? activeFilesystem;
          const { entries: result } = await listFolder(imgPath, nodePath, nodeFs || null, forkModeRef.current === "list");
          children = result
            .filter((e) => e.is_dir)
            .map((e): TreeNode => ({
              name: e.name,
              path: nodePath === "/" ? `/${e.name}` : `${nodePath}/${e.name}`,
              nodeType: "dir",
              children: null,
              expanded: false,
              fs: node.fs,
            }));
          children = await probeSubfolders(imgPath, children, forkModeRef.current === "list", nodeFs || null);
        }
        return { ...node, expanded: true, children };
      }));
    }
    setTree(await expandNode(tree));
  }

  function findNodeByPath(nodes: TreeNode[], target: string): TreeNode | null {
    for (const n of nodes) {
      if (n.path === target) return n;
      if (n.children) {
        const found = findNodeByPath(n.children, target);
        if (found) return found;
      }
    }
    return null;
  }

  function handleTreeSelect(path: string, fs?: string) {
    if (!imagePath) return;

    if (path === "__root") {
      setSidebarPath("__root");
      const audio = buildAudioEntries(cueTracks);
      const audioCount = audio.filter((e) => !e.is_data).length;
      if (audio.length > 0) {
        navIdRef.current++;
        setAudioEntries(audio);
        setEntries([]);
        setViewMode("audio");
        setCurrentPath("__root");
        setStatusText(`Audio tracks: ${audioCount} · Data tracks: ${audio.length - audioCount}`);
      } else {
        loadDirectory(imagePath, "/");
      }
      return;
    }

    if (path.startsWith("__session_")) {
      setSidebarPath(path);
      const sessionNum = parseInt(path.replace("__session_", ""), 10);
      const sessionTracks = cueTracks.filter((t) => t.session === sessionNum);

      // A data session's content is the filesystem inside it, the same as its
      // data track — go there rather than listing the one track. An audio
      // session has no filesystem to enter, so it still lists its tracks;
      // playing starts from a track, not from the session holding them.
      if (sessionTracks.some((t) => t.is_data) && !sessionTracks.some((t) => !t.is_data)) {
        const firstFs = discFilesystems.find((fs) => sessionTracks.some((t) => viewTrack(fs) === t.number))
          ?? firstBrowsableFs(discFilesystems);
        if (firstFs) {
          loadDirectory(imagePath, "/", firstFs, firstFs);
          return;
        }
      }

      navIdRef.current++;
      const audio = buildAudioEntries(sessionTracks);
      const audioCount = audio.filter((e) => !e.is_data).length;
      setAudioEntries(audio);
      setEntries([]);
      setViewMode("audio");
      setCurrentPath(path);
      setStatusText(`Session ${sessionNum} — Audio tracks: ${audioCount} · Data tracks: ${audio.length - audioCount}`);
      return;
    }

    // Picking an audio track plays it. The list stays on the whole disc rather
    // than narrowing to the one track: a single-row listing is not somewhere to
    // be, and the point of choosing a track is to hear it.
    if (path.startsWith("__audio_")) {
      setSidebarPath(path);
      const trackNum = parseInt(path.replace("__audio_", ""), 10);
      const track = cueTracks.find((t) => t.number === trackNum && !t.is_data);
      if (track) {
        navIdRef.current++;
        const all = buildAudioEntries(cueTracks);
        const audioCount = all.filter((e) => !e.is_data).length;
        setAudioEntries(all);
        setEntries([]);
        setViewMode("audio");
        setCurrentPath("__root");
        setStatusText(`Audio tracks: ${audioCount} · Data tracks: ${all.length - audioCount}`);
        const entry = buildAudioEntries([track])[0];
        if (entry) playTrack(entry);
      }
      return;
    }

    // A data track's content is the filesystem inside it, so go there rather
    // than showing a one-row list of the track itself.
    if (path.startsWith("__track_")) {
      setSidebarPath(path);
      const trackNum = parseInt(path.replace("__track_", ""), 10);
      const firstFs = firstBrowsableFs(trackFilesystems(discFilesystems, trackNum));
      if (firstFs) loadDirectory(imagePath, "/", firstFs, firstFs);
      return;
    }

    // A path table maps every directory on the disc to its starting sector, so
    // following an entry is exactly what the index is for: go to that folder in
    // ISO 9660, the filesystem the table describes. The Path Table view itself
    // serves nothing below its root, so navigating within it would only ever
    // produce an empty pane.
    if (path.startsWith("__pt_")) {
      const target = path.slice("__pt_".length) || "/";
      loadDirectory(imagePath, target, "ISO 9660", "ISO 9660");
      return;
    }

    if (path.startsWith("__fs_")) {
      setSidebarPath(path);
      const fsName = findNodeByPath(tree, path)?.name ?? "";
      // loadDirectory's syncSidebarTree expands this filesystem node with its
      // folder tree and collapses sibling filesystem nodes.
      loadDirectory(imagePath, "/", fsName, fsName);
      return;
    }

    if (!path.startsWith("__")) {
      setSidebarPath(path);
      // Load the folder from the filesystem it was clicked in. Without this a
      // hybrid disc used whichever filesystem was already active, so clicking
      // Joliet's MUSIC could ask ISO 9660 for it — and asking ISO 9660 for a
      // Joliet-only path is what produced "Directory not found".
      loadDirectory(imagePath, path, fs ?? "", fs ?? (activeFilesystem || undefined));
    }
  }

  // Open the custom menu at the cursor with a Download action.
  function openDownloadMenu(
    e: React.MouseEvent,
    items: { label: string; title?: string; icon?: IconName; run: () => void }[],
  ) {
    e.preventDefault();
    e.stopPropagation();
    const x = Math.min(e.clientX, window.innerWidth - 210);
    const y = Math.min(e.clientY, window.innerHeight - (26 * items.length + 16));
    setCtxMenu({ x, y, items });
  }

  function sectorLocationAction(path: string, filesystem: string | null) {
    if (!imagePath || (filesystem && !["ISO 9660", "Joliet", "Rock Ridge", "High Sierra", "HFS"].includes(filesystem) && viewTrack(filesystem) === null)) return [];
    const image = imagePath;
    return [{ label: "Sector Location…", icon: "search" as IconName, run: () => setEntryTool({ imagePath: image, filePath: path, filesystem, kind: "location" }) }];
  }

  function entryToolActions(entry: DiscEntry) {
    if (!imagePath) return [];
    const image = imagePath;
    const filePath = currentPath === "/" ? `/${entry.name}` : `${currentPath}/${entry.name}`;
    const filesystem = activeFilesystem || null;
    return [
      ...sectorLocationAction(filePath, filesystem),
      ...(!entry.is_dir ? [{ label: "Calculate Hashes…", icon: "index" as IconName, run: () => {
        withXaChoice(entry.is_xa ? 1 : 0, mode => setEntryTool({ imagePath: image, filePath, filesystem, kind: "hashes", xaMode: mode, isXa: entry.is_xa }));
      } }] : []),
    ];
  }

  // Right-click on a sidebar node: folders and filesystem roots download.
  function handleTreeContextMenu(node: TreeNode, e: React.MouseEvent) {
    if (!imagePath) return;
    if (node.nodeType === "dir" && !node.path.startsWith("__")) {
      openDownloadMenu(e, [{ label: "Download", run: () => {
        (async () => {
          const base = defaultDownloadPath || await open({ directory: true, title: tr("Choose destination for \"{0}\"", shownName(node.name)) }) as string | null;
          if (!base) return;
          const count = await countXaIn(node.path, activeFilesystem || null);
          withXaChoice(count, (xaMode) => runExtraction("save_directory", { imagePath, dirPath: node.path, destPath: `${base}/${hostName(node.name)}`, filesystem: activeFilesystem || null, appleDouble: forkModeRef.current === "appledouble", xaMode }, true));
        })();
      } }, ...sectorLocationAction(node.path, node.fs || activeFilesystem || null)]);
    } else if (node.nodeType === "filesystem") {
      openDownloadMenu(e, [{ label: "Download", run: () => {
        (async () => {
          const base = defaultDownloadPath || await open({ directory: true, title: tr("Choose destination for \"{0}\"", shownName(node.name)) }) as string | null;
          if (!base) return;
          const count = await countXaIn("/", node.name || null);
          withXaChoice(count, (xaMode) => runExtraction("save_directory", { imagePath, dirPath: "/", destPath: `${base}/${hostName(node.name)}`, filesystem: node.name || null, appleDouble: forkModeRef.current === "appledouble", xaMode }, true));
        })();
      } }, ...sectorLocationAction("/", node.name || null)]);
    }
    else if (node.nodeType === "root" && viewMode === "filesystem") {
      const items = sectorLocationAction("/", activeFilesystem || firstBrowsableFs(discFilesystems) || null);
      if (items.length) openDownloadMenu(e, items);
    }
    // Other node kinds: default menu is suppressed globally; nothing to show.
  }

  // How many CD-XA streaming files a subtree holds (0 for filesystems that have
  // no such concept, so they are never prompted).
  function countXaIn(dirPath: string, filesystem: string | null): Promise<number> {
    if (!imagePath) return Promise.resolve(0);
    return invoke<number>("count_xa_files", { imagePath, dirPath, filesystem }).catch(() => 0);
  }

  // Ask how CD-XA files should be written before extracting anything that contains
  // them; go straight through when there are none. Every extraction entry point
  // funnels through here so no path can silently pick a sector width — which is
  // the mistake that produced differing file sizes in the first place.
  function withXaChoice(count: number, run: (mode: number) => unknown) {
    if (xaDefault !== "ask") {
      void run(xaDefault);          // already told us once
    } else if (count > 0) {
      setXaRemember(false);
      setXaPrompt({ count, run: (mode) => { void run(mode); } });
    } else {
      void run(0);                  // nothing XA here, nothing to decide
    }
  }

  // The row's download button: same as the context menu's first item, but asks when the
  // target holds CD-XA files rather than assuming a mode.
  // Where an entry of the current listing lives. The Path Table lists full paths
  // into the ISO 9660 view.
  function entryTarget(entry: DiscEntry): { path: string; filesystem: string | null } {
    if (activeFilesystem === "Path Table") return { path: entry.name, filesystem: "ISO 9660" };
    return { path: currentPath === "/" ? `/${entry.name}` : `${currentPath}/${entry.name}`, filesystem: activeFilesystem || null };
  }

  async function saveEntryAsking(entry: DiscEntry) {
    if (!imagePath) return;
    const { path: entryPath, filesystem } = entryTarget(entry);
    const count = entry.is_dir
      ? await countXaIn(entryPath, filesystem)
      : (entry.is_xa ? 1 : 0);
    withXaChoice(count, (mode) => saveEntry(entry, mode));
  }

  // xaMode: 0 = file content, 1 = keep subheader (2336), 2 = raw sectors (2352).
  async function saveEntry(entry: DiscEntry, xaMode = 0) {
    if (!imagePath) return;
    const { path: entryPath, filesystem } = entryTarget(entry);
    const name = hostName(entryPath.split("/").pop() || imageName);

    if (entry.is_dir) {
      const base = defaultDownloadPath || await open({ directory: true, title: tr("Choose destination for \"{0}\"", shownName(entry.name)) }) as string | null;
      if (!base) return;
      await runExtraction("save_directory", { imagePath, dirPath: entryPath, destPath: `${base}/${name}`, filesystem, appleDouble: forkModeRef.current === "appledouble", xaMode }, true);
    } else {
      const destPath = defaultDownloadPath
        ? `${defaultDownloadPath}/${name}`
        : await save({ defaultPath: name });
      if (!destPath) return;
      const ok = await runExtraction("save_file", { imagePath, filePath: entryPath, destPath, filesystem, appleDouble: forkModeRef.current === "appledouble", xaMode }, false);
      // The record on the disc holds zero bytes — tell the user the empty
      // result is by design, not a failed download.
      if (ok && !entry.is_dir && entry.size_bytes === 0 && !skipEmptyFileNotice) setEmptyFileNotice(entry.name);
    }
  }

  async function saveAudioTrack(entry: AudioEntry) {
    if (!imagePath || physicalDiscActive || entry.is_data) return;
    const selection = physicalDriveSelection.current;
    const ext = audioFormat;
    const paired = ext === "flac_mp3";
    const base = trackFileName(entry.track_number);
    const destPath = paired
      ? defaultDownloadPath || await open({ directory: true, title: tr("Choose destination for audio") })
      : defaultDownloadPath
      ? `${defaultDownloadPath}/${base}.${ext}`
      : await save({
          defaultPath: `${base}.${ext}`,
          filters: [{ name: ext === "flac" ? "FLAC Audio" : ext === "mp3" ? "MP3 Audio" : "WAV Audio", extensions: [ext] }],
        });
    if (!destPath || selection !== physicalDriveSelection.current) return;
    const tags = audioCd.tagsForTrack(entry.track_number);
    if (paired) {
      const progress = new Channel<number>(number => setExtractStatus(trackFileName(number)));
      await runExtraction("save_browse_audio_tracks", { progress, request: {
        cue_path: imagePath, directory: destPath, gap_mode: gapMode, format: ext,
        album_name: exportAlbumName(), tags: audioCd.albumTags,
        tracks: [{ number: entry.track_number, title: exportTrackTitle(entry.track_number) }],
      } }, true);
      return;
    }
    try {
      await invoke(tags ? "save_tagged_audio_track" : "save_audio_track", {
        cuePath: imagePath,
        ...(tags ? { tags } : {}),
        trackNumber: entry.track_number,
        destPath,
        format: ext,
        gapMode,
      });
    } catch (e) { setError(String(e)); }
  }

  async function exportFlacAlbum() {
    if (!imagePath || !audioCd.available) return;
    const navigation = navIdRef.current;
    const directory = defaultDownloadPath || await open({ directory: true, title: tr("Choose destination for audio") });
    if (!directory || navigation !== navIdRef.current) return;
    await runExtraction("save_flac_album", {
      cuePath: imagePath, directory, name: exportAlbumName(), tags: audioCd.albumTags,
    }, true);
  }

  // Decode an audio track to WAV and load it into the player bar (autoplays).
  async function playTrack(entry: AudioEntry) {
    if (!imagePath || entry.is_data || physicalDiscActive) return;
    const request = ++audioRequest.current;
    const selection = physicalDriveSelection.current;
    const stale = () => request !== audioRequest.current || selection !== physicalDriveSelection.current;
    setAudioLoading(entry.track_number);
    try {
      const buf = await invoke<ArrayBuffer>("audio_track_wav", { cuePath: imagePath, trackNumber: entry.track_number, gapMode });
      if (stale()) return;
      const url = URL.createObjectURL(new Blob([buf], { type: "audio/wav" }));
      setAudioUrl((prev) => { if (prev) URL.revokeObjectURL(prev); return url; });
      setPlayingTrack(entry.track_number);
    } catch (e) {
      if (!stale()) setError(String(e));
    } finally {
      if (request === audioRequest.current) setAudioLoading(null);
    }
  }

  // Continue to the next audio track on the disc. Driven from the full track list
  // rather than whatever the table happens to be showing, so playback keeps going
  // even when a single track was opened from the sidebar. Data tracks are skipped;
  // reaching the last track simply stops.
  function adjacentTrack(dir: 1 | -1): TrackInfo | undefined {
    if (playingTrack === null) return undefined;
    const idx = cueTracks.findIndex((t) => t.number === playingTrack);
    if (idx < 0) return undefined;
    const rest = dir > 0 ? cueTracks.slice(idx + 1) : cueTracks.slice(0, idx).reverse();
    return rest.find((t) => !t.is_data);
  }

  function stepTrack(dir: 1 | -1) {
    const t = adjacentTrack(dir);
    if (t) void playTrack(buildAudioEntries([t])[0]);
  }

  // Skip-back restarts the current track unless we're still near its start, which
  // is what every other music player does with the same button.
  function skipBack() {
    const el = audioElRef.current;
    if (el && el.currentTime > 3) { el.currentTime = 0; return; }
    if (adjacentTrack(-1)) stepTrack(-1);
    else if (el) el.currentTime = 0;
  }

  function playNextTrack() {
    if (autoAdvance) stepTrack(1);
  }

  function togglePlay() {
    const el = audioElRef.current;
    if (!el) return;
    if (el.paused) void el.play(); else el.pause();
  }

  function closePlayer() {
    setAudioUrl((prev) => { if (prev) URL.revokeObjectURL(prev); return null; });
    setPlayingTrack(null);
    setIsPlaying(false);
    setAudioPos(0);
    setAudioDur(0);
  }

  // Stop playback when the image is closed/changed.
  useEffect(() => { closePlayer(); /* eslint-disable-next-line */ }, [imagePath]);

  function navigateUp() {
    if (!imagePath || currentPath === "/" || viewMode === "audio") return;
    const parent = currentPath.substring(0, currentPath.lastIndexOf("/")) || "/";
    loadDirectory(imagePath, parent);
  }

  const breadcrumbs = currentPath === "/" || viewMode === "audio"
    ? [{ label: imageName || "Root", path: "/" }]
    : [
        { label: imageName || "Root", path: "/" },
        ...currentPath.split("/").filter(Boolean).map((part, i, arr) => ({
          label: shownName(part),
          path: "/" + arr.slice(0, i + 1).join("/"),
        })),
      ];

  const fsCols: { key: keyof ColWidths; label: string }[] = [
    { key: "name", label: "Name" },
    { key: "size", label: "Size" },
    { key: "lba", label: "LBA" },
    { key: "modified", label: "Modified" },
    { key: "save", label: "" },
  ];

  // Every track row can be saved now — audio to a file, a data track to a
  // folder of its files — so the column follows the presence of tracks rather
  // than of audio specifically.
  const showTrackSave = audioEntries.length > 0;

  const audioCols: { key: keyof ColWidths; label: string }[] = [
    { key: "name", label: "Track" },
    { key: "size", label: "Duration" },
    { key: "lba", label: "Start Sector" },
    { key: "modified", label: "Format" },
    ...(showTrackSave ? [{ key: "save" as keyof ColWidths, label: "Save" }] : []),
  ];

  const cols = viewMode === "audio" ? audioCols : fsCols;

  // Pull the build token out of redumper's --version string for the settings
  // label, e.g. "redumper (build: b720)" → "b720". Falls back to plain
  // "Redumper" when the version is unknown (external binary / error).
  const redumperBuild = redumperVersion.match(/build[:_\s-]*([0-9a-z.]+)/i)?.[1];
  const redumperLabel = redumperBuild ? `Redumper (build: ${redumperBuild})` : "Redumper";

  const showLaunch = !showSettings && workspaceMode === "browse" && !imagePath && viewMode !== "empty-drive";
  const settingsIcon = (<svg viewBox="0 0 24 24" width="24" height="24" fill="currentColor">
              <path fillRule="evenodd" d="M10.25,4.71L10.36,1.63L13.64,1.63L13.75,4.71A7.5,7.5,0,0,1,15.92,5.61L18.17,3.51L20.5,5.83L18.4,8.08A7.5,7.5,0,0,1,19.29,10.25L22.37,10.36L22.37,13.64L19.29,13.75A7.5,7.5,0,0,1,18.4,15.92L20.5,18.17L18.17,20.5L15.92,18.4A7.5,7.5,0,0,1,13.75,19.29L13.64,22.37L10.36,22.37L10.25,19.29A7.5,7.5,0,0,1,8.08,18.4L5.83,20.5L3.51,18.17L5.61,15.92A7.5,7.5,0,0,1,4.71,13.75L1.63,13.64L1.63,10.36L4.71,10.25A7.5,7.5,0,0,1,5.61,8.08L3.51,5.83L5.83,3.51L8.08,5.61A7.5,7.5,0,0,1,10.25,4.71ZM15.5,12A3.5,3.5,0,0,0,8.5,12A3.5,3.5,0,0,0,15.5,12Z" />
            </svg>);
  const toolsControl = (<div className="tools-menu-wrap" ref={toolsMenuRef}>
            <button
              className={`btn-tools${showLaunch ? " launch-icon" : ""}${showTools ? " btn-tools--open" : ""}`}
              title={tr("Tools")}
              aria-label={tr("Tools")}
              aria-expanded={showTools}
              onClick={() => setShowTools(v => !v)}
            >
              {/* Inlined rather than imported so it inherits currentColor and
                  follows the theme, the way every other toolbar icon does.
                  The viewBox is cropped to the artwork, which the original
                  artboard padded by a quarter of its height. Sized against the
                  gear's *drawn* size rather than its box: that icon fills only
                  86% of its 24px viewBox, so 21px here matches it. */}
              <svg viewBox="21 11 375 390" width="20" height="21" aria-hidden="true"
                fill="currentColor" fillRule="nonzero" clipRule="evenodd">
                <path d="M287.288,254.025c-3.021,-3.008 -7.113,-4.688 -11.058,-5c-8.125,-0.654 -16.387,-3.787 -22.612,-10.012c-6.275,-6.263 -9.617,-14.396 -10.013,-22.613c-0.2,-4.021 -1.946,-7.992 -5.012,-11.062c-6.733,-6.742 -17.683,-6.742 -24.429,0l-10.708,10.704l-111.046,-108.296c0,0 -5.392,-4.487 -6.183,-8.562c-0.938,-4.854 -1.708,-11.2 -6.913,-15.733c-9.462,-8.246 -25.296,-21.05 -35.162,-28.021c-4.158,-2.938 -7.038,-2.312 -9.942,0.596l-7.542,7.546c-2.904,2.904 -3.538,5.779 -0.592,9.933c6.971,9.875 19.763,25.696 28.021,35.167c4.533,5.208 10.875,5.971 15.729,6.917c4.079,0.788 8.562,6.188 8.562,6.188l108.288,111.042l-10.696,10.708c-6.746,6.746 -6.746,17.692 0,24.438c3.071,3.062 7.037,4.804 11.058,5.004c8.217,0.4 16.354,3.733 22.621,10.004c6.221,6.225 9.35,14.492 10.013,22.625c0.312,3.938 1.979,8.033 5,11.042l69.054,69.067c13.496,13.492 35.379,13.496 48.863,0l13.762,-13.762c13.496,-13.5 13.492,-35.371 0,-48.871l-69.063,-69.046Z" />
                <path d="M392.308,94.492l-64.713,35.546l-29.442,-17.85l0.733,-34.433l67.012,-36.804c-31.196,-27.833 -79.079,-26.783 -109.017,3.15c-19.125,19.125 -26.446,45.571 -21.996,70.317c1.042,5.829 -0.404,11.929 -5.246,16.779l-45.154,45.158l18.846,18.387l0.108,-0.121c6.133,-6.125 14.279,-9.496 22.946,-9.496c8.658,0 16.812,3.371 22.929,9.496c2.992,3 5.321,6.496 6.929,10.279l21.9,-21.904c4.933,-4.925 11.954,-6.629 18.238,-5.017c25.233,6.458 53.087,-1.704 72.875,-21.496c16.996,-16.996 24.663,-39.775 23.05,-61.992Z" />
                <path d="M165.25,232.813l0.117,-0.113l-18.375,-18.846l-108.179,108.175c-13.854,13.854 -13.854,36.3 0,50.15c13.846,13.85 36.3,13.85 50.15,0l86.571,-86.563c-3.779,-1.612 -7.283,-3.929 -10.279,-6.933c-12.65,-12.646 -12.646,-33.221 -0.004,-45.871Z" />
              </svg>
            </button>
            {showTools && (
              <div className="tools-menu">
                {/* These need an open image, which the launch page never has. */}
                {!showLaunch && <>
                  <button type="button" className="tools-menu-item" disabled={!imagePath}
                    onClick={() => { setShowTools(false); setDiscInfoPath(imagePath); }}>
                    <span>{tr("Disc Info")}</span>
                  </button>
                  {audioCd.available && <button type="button" className="tools-menu-item"
                    onClick={() => { setShowTools(false); audioCd.showAlbum(); }}>
                    <span>{tr("Look Up Album")}</span>
                    {audioCd.releases > 0 && <span className="audio-cd-matches">{tr("{0} matches", audioCd.releases)}</span>}
                  </button>}
                  {audioCd.available && <button type="button" className="tools-menu-item"
                    onClick={() => { setShowTools(false); audioCd.startVerification(); }}>
                    <span>{tr("Verify Audio Rip")}</span>
                  </button>}
                  {audioCd.available && cueTracks.length > 0 && cueTracks.every(track => !track.is_data) &&
                    <button type="button" className="tools-menu-item"
                      onClick={() => { setShowTools(false); void exportFlacAlbum(); }}>
                      <span>{tr("Export Album as FLAC + CUE")}</span>
                    </button>}
                  <button type="button" className="tools-menu-item" disabled={!sourceImagePath}
                    title={tr("Sector View (opens in its own window)")}
                    onClick={() => {
                      setShowTools(false);
                      invoke("open_sector_view_window", { imagePath: sourceImagePath, lba: 0, compareImagePath: null }).catch(() => {});
                    }}>
                    <span>{tr("Sector View")}</span>
                  </button>
                  <button type="button" className="tools-menu-item" disabled={!imagePath}
                    title={tr("Dates & Times — PVD volume dates + latest file/folder date on the whole disc")}
                    onClick={() => {
                      setShowTools(false);
                      setDateReport("loading");
                      const selection = physicalDriveSelection.current;
                      invoke<DateReport>("disc_date_report", { imagePath, filesystem: null })
                        .then((report) => setDateReport(selection === physicalDriveSelection.current ? report : null))
                        .catch((e) => { setDateReport(null); setError(String(e)); });
                    }}>
                    <span>{tr("Dates & Times")}</span>
                  </button>
                  <button type="button" className="tools-menu-item" disabled={!imagePath || viewMode !== "filesystem"}
                    title={tr("Export file list (CSV / JSON / TXT / DFXML)")}
                    onClick={() => { setShowTools(false); void exportFileList(); }}>
                    <span>{tr("Export File List")}</span>
                  </button>
                  <button type="button" className="tools-menu-item"
                    disabled={!sourceImagePath || !/\.(iso|cue)$/i.test(sourceImagePath)}
                    title={tr("Skeleton creation supports ISO and CUE/BIN images.")}
                    onClick={() => { setShowTools(false); setSkeletonImagePath(sourceImagePath); }}>
                    <span>{tr("Create Skeleton")}</span>
                  </button>
                  <div className="tools-menu-separator" role="separator" />
                </>}
                <button type="button"
                  className="tools-menu-item"
                  onClick={() => { setShowTools(false); setShowBatch(true); void scanBatch(); }}
                >
                  <span>{tr("Batch Convert…")}</span>
                  <span className="tools-menu-hint">{tr("Encrypt, decrypt or repackage a folder of images")}</span>
                </button>
                <button type="button"
                  className="tools-menu-item"
                  onClick={() => { setShowTools(false); setShowBatchExtract(true); void scanBx(); }}
                >
                  <span>{tr("Batch Extract…")}</span>
                  <span className="tools-menu-hint">{tr("Extract a folder of images into per-disc folders")}</span>
                </button>
              </div>
            )}
          </div>);

  if (IS_SECTOR_VIEW_WINDOW) {
    if (!svParams) return null;
    return (
      <SectorView
        imagePath={svParams.imagePath}
        initialLba={svParams.lba}
        initialCompareImagePath={svParams.compareImagePath}
        onClose={() => getCurrentWindow().close()}
      />
    );
  }

  return (
    <div className="app">
      {isDragOver && (
        <div className="drag-overlay">
          <div className="drag-overlay-inner">
            <div className="drag-overlay-icon"><Icon name="disc" /></div>
            <p>{tr("Drop disc image to open")}</p>
          </div>
        </div>
      )}
      {!showLaunch && <div className={`toolbar${showSettings ? " toolbar-settings" : ""}`} onKeyDown={e => {
        if (showSettings && e.key === "Escape") { e.stopPropagation(); closeSettings(); }
      }}>
        {showSettings ? <>
          <div className="toolbar-left dump-toolbar-title">{tr("Settings")}</div>
          <div className="toolbar-center settings-tabs" role="group" aria-label={tr("Settings sections")}>
            <button autoFocus aria-pressed={settingsTab === "general"} onClick={() => setSettingsTab("general")}>{tr("General")}</button>
            <button aria-pressed={settingsTab === "dumping"} onClick={() => setSettingsTab("dumping")}>{tr("Dumping")}</button>
            <button aria-pressed={settingsTab === "advanced"} onClick={() => setSettingsTab("advanced")}>{tr("Advanced")}</button>
          </div>
        </> : workspaceMode === "browse" ? <>
        <div className="toolbar-left">
          {toolsControl}
        </div>
        <div className="toolbar-center">
          {!mountedDevice && (
            sourceImagePath
              ? <button className="btn-open btn-close-disc" onClick={ejectImage}>{tr("Close Disc Image")}</button>
              : <button className="btn-open" onClick={openImage}>{tr("Open Disc Image")}</button>
          )}
          {mountedDevice
            ? <button className="btn-open btn-open-secondary btn-unmount" onClick={unmountImage}>{tr("Unmount Disc Image")}</button>
            : mountLabel
              ? <button className="btn-open btn-open-secondary" onClick={mountImage} disabled={mounting}>{tr(mountLabel)}</button>
              : null
          }
          {platform === "linux" && sourceImagePath && isCdemuEmulatable(sourceImagePath) && (
            <button className="btn-open btn-open-secondary" onClick={emulateDrive} disabled={emulating}>
              {emulating ? tr("Loading…") : tr("Emulate Drive")}
            </button>
          )}
          <div className="drive-menu-wrap">
            {physicalDiscActive
              ? <button className="btn-open btn-open-secondary btn-unmount btn-eject" onClick={ejectDisc} title={tr("Eject Disc")} aria-label={tr("Eject Disc")}><Icon name="eject" /></button>
              : !sourceImagePath && <button className="btn-open btn-open-secondary" onClick={enterDumpMode}>{tr("Open Disc in Drive")}</button>
            }
          </div>

          {physicalDiscActive && !mountedDevice && (
            <button className="btn-dump" onClick={enterDumpMode} title={tr("Dump disc to image files")}>{tr("Dump Disc")}</button>
          )}
          {imagePath && (viewMode === "filesystem" || audioEntries.some((e) => !e.is_data)) && (
            <>
              <button className="btn-dump" onClick={() => dumpContents()} title={tr("Extract all disc contents to a folder")}>{tr("Extract All")}</button>
              {viewMode === "filesystem" && selected.size > 0 && (
                <button className="btn-dump" onClick={saveSelected} title={tr("Save the ticked files/folders to a folder")}>{tr("Save Selected ({0})", selected.size)}</button>
              )}
              {wiiuConvInfo?.is_wiiu && (
                <div className="wiiu-convert" onMouseLeave={() => setWiiuMenuOpen(false)}>
                  <button
                    className="btn-dump"
                    onClick={() => setWiiuMenuOpen((o) => !o)}
                    disabled={convRunning}
                    title={tr("Repackage this Wii U disc image to a raw .wud or .iso (byte-identical; encryption state preserved)")}
                  >{tr("Convert ▾")}</button>
                  {wiiuMenuOpen && (
                    <div className="wiiu-convert-menu">
                      <button onClick={() => convertCurrentWiiu("wud")}>{tr("Convert to .wud")}</button>
                      <button onClick={() => convertCurrentWiiu("iso")}>{tr("Convert to .iso")}</button>
                      {wiiuConvInfo.is_raw && (
                        <>
                          <button onClick={convertCurrentWiiuWux}>{tr("Compress to .wux")}</button>
                          <label
                            className="wiiu-convert-verify"
                            onClick={(e) => e.stopPropagation()}
                          >
                            <input
                              type="checkbox"
                              checked={wuxVerify}
                              onChange={(e) => setWuxVerify(e.target.checked)}
                            />{tr("Verify after compress")}</label>
                        </>
                      )}
                    </div>
                  )}
                </div>
              )}
              {ps3Info?.is_ps3 && (
                <button
                  className="btn-dump"
                  onClick={convertCurrentPs3}
                  disabled={!ps3Info.has_key || convRunning}
                  title={ps3Info.has_key
                    ? tr("{0} this PS3 ISO using {1}", tr(ps3Info.encrypted ? "Decrypt" : "Encrypt"), ps3Info.key_path?.split(/[/\\]/).pop())
                    : tr("Place an .ird, .key or .dkey file with the same name beside this ISO to enable")}
                >
                  {ps3Info.encrypted ? tr("Decrypt") : tr("Encrypt")}
                </button>
              )}
            </>
          )}
          {imagePath && viewMode === "filesystem" && (
            <button className="btn-icon btn-icon--up" onClick={navigateUp} disabled={currentPath === "/"} title={tr("Up")}><Icon name="arrow-up" /></button>
          )}
          {imagePath && damagedRanges.length > 0 && (
            <button className="btn-icon btn-icon--warn" onClick={buildDamagedReport} title={tr("Damaged-sector report — files in unreadable areas")}><Icon name="warning" /></button>
          )}

        </div>
        </> : <>
          <div className="toolbar-left" aria-hidden="true" />
          <div className="toolbar-center dump-toolbar-center">
            <button className="btn-open btn-open-secondary" onClick={browseDisc} disabled={dump.running}
              title={dump.running ? tr("Available when the dump finishes") : undefined}>{tr(dumpSelectedDrive?.has_disc ? "Browse Disc" : "Main Menu")}</button>
            <div className="dump-toolbar-action-slot" ref={setDumpActionsTarget} />
          </div>
        </>}
        <div className="toolbar-right">
          <button ref={settingsGearRef} className={`btn-settings${showSettings ? " btn-settings--open" : ""}`} title={tr("Settings")} aria-pressed={showSettings} onClick={() => {
            if (showSettings) { closeSettings(); return; }
            setSettingsTab(workspaceMode === "dump" ? "dumping" : "general"); setShowTools(false); setShowSettings(true);
          }}>
            {settingsIcon}
          </button>
        </div>
      </div>}
      {showSettings && (
        <main className="settings-workspace" aria-label={tr("Settings")} onKeyDown={e => {
          if (e.key === "Escape") { e.stopPropagation(); closeSettings(); }
        }}>
          <div className="settings-content">
          {settingsTab !== "general" ? <div className="settings-dumping">
            <DumpSettings value={dumpOptions} audioFormat={audioFormat} disabled={dump.running} advanced={settingsTab === "advanced"} onChange={options => {
              setDumpOptions(options); localStorage.setItem("dumpOptions", JSON.stringify(options));
            }} />
            {settingsTab === "advanced" && <fieldset className="dump-settings" disabled={dump.running}><legend>Redumper</legend>
            <div className="settings-row">
              <span className="settings-label">{localizeMessage(redumperLabel)}</span>
              <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
                <div className="settings-radio-group">
                  {(["internal", "external"] as const).map(src => (
                    <label key={src} className="settings-radio">
                      <input
                        type="radio"
                        name="redumperSource"
                        value={src}
                        checked={redumperSource === src}
                        onChange={() => handleRedumperSourceChange(src)}
                      />
                      {tr(src === "internal" ? "Internal" : "External")}
                    </label>
                  ))}
                </div>
                {redumperSource === "external" && (
                  <button className="btn-open btn-open-secondary settings-path-btn" onClick={pickRedumperExternal}>
                    {redumperExternalPath || tr("Not set — click to choose")}
                  </button>
                )}
              </div>
            </div>
            </fieldset>}
          </div> : <div className="settings-panel">
          <section className="settings-col settings-group" aria-labelledby="settings-app-heading">
            <h2 id="settings-app-heading">{tr("App")}</h2>
            <div className="settings-row">
              <label className="settings-label" htmlFor="interface-language">{tr("Language")}</label>
              <select id="interface-language" className="settings-input" value={language} onChange={e => setLanguage(e.target.value)}>
                <option value="system">{tr("System default")}</option>
                {LANGUAGES.map(([code, name]) => <option key={code} value={code} lang={code}>{name}</option>)}
              </select>
            </div>
            <div className="settings-row">
              <label className="settings-label" htmlFor="interface-theme">{tr("Theme")}</label>
              <select id="interface-theme" className="settings-input" value={theme}
                onChange={e => setTheme(e.currentTarget.value as typeof theme)}>
                <option value="system">{tr("System")}</option>
                <option value="light">{tr("Light")}</option>
                <option value="dark">{tr("Dark")}</option>
              </select>
            </div>
            <div className="settings-row">
              <span className="settings-label">{tr("Default Download Location")}</span>
              <button className="btn-open btn-open-secondary settings-path-btn" onClick={pickDownloadLocation}>
                {defaultDownloadPath || tr("Not set — click to choose")}
              </button>
            </div>
            <div className="settings-row">
              <span className="settings-label">{tr("Select checkboxes")}</span>
              <label className="settings-radio" title={tr("Adds a checkbox to every row so several files or folders can be saved in one go. Off by default, since most extractions are a single item.")}>
                <input
                  type="checkbox"
                  checked={showSelect}
                  onChange={(e) => setShowSelect(e.target.checked)}
                />{tr("Show, for saving several items at once")}</label>
            </div>
            <div className="settings-row">
              <span className="settings-label">{tr("Open Source Notices")}</span>
              <button className="btn-open btn-open-secondary settings-path-btn" onClick={() => setShowLicenses(true)}>{tr("View licenses")}</button>
            </div>
          </section>
          <section className="settings-col settings-group" aria-labelledby="settings-disc-heading">
            <h2 id="settings-disc-heading">{tr("Disc handling")}</h2>
            <div className="settings-row">
              <label className="settings-label" htmlFor="audio-format">{tr("Save Audio (PCM) as")}</label>
              <select id="audio-format" className="settings-input settings-disc-select" value={audioFormat}
                onChange={e => {
                  const format = e.target.value as AudioFormat;
                  setAudioFormat(format);
                  localStorage.setItem("audioFormat", format);
                }}
                title={tr("WAV is uncompressed, FLAC is lossless, and MP3 uses lossy compression.")}>
                <option value="wav">.wav</option>
                <option value="flac">.flac</option>
                <option value="mp3">.mp3</option>
                <option value="flac_mp3">FLAC + MP3</option>
              </select>
            </div>
            <div className="settings-row">
              <label className="settings-label" htmlFor="mac-encoding">{tr("Mac filename encoding")}</label>
              <select id="mac-encoding" className="settings-input settings-disc-select" value={hfsEncoding}
                onChange={e => setHfsEncoding(e.target.value as typeof hfsEncoding)}
                title={tr("Auto detects encoding from filenames. Mac OS Roman is for Western names; Shift-JIS is for Japanese names.")}>
                <option value="auto">{tr("Auto")}</option>
                <option value="roman">Mac OS Roman</option>
                <option value="shift-jis">Shift-JIS</option>
              </select>
            </div>
            <div className="settings-row">
              <label className="settings-label" htmlFor="mac-forks">{tr("Mac resource forks")}</label>
              <select id="mac-forks" className="settings-input settings-disc-select" value={forkMode}
                onChange={e => setForkMode(e.target.value as ForkMode)}
                title={tr("Hide resource forks, list them as separate .[R] entries, or preserve them on extraction as AppleDouble ._NAME sidecar files.")}>
                <option value="hide">{tr("Hide")}</option>
                <option value="list">{tr("List as .[R]")}</option>
                <option value="appledouble">AppleDouble</option>
              </select>
            </div>
            <div className="settings-row">
              <label className="settings-label" htmlFor="audio-gaps">{tr("Gap handling")}</label>
              <select id="audio-gaps" className="settings-input settings-disc-select" value={gapMode}
                onChange={e => setGapMode(e.target.value as typeof gapMode)}
                title={tr("Append gaps to either adjoining track to keep their audio. Leaving out gaps discards that audio.")}>
                <option value="previous">{tr("Append gaps to previous track")}</option>
                <option value="next">{tr("Append gaps to next track")}</option>
                <option value="leave-out">{tr("Leave out gaps")}</option>
              </select>
            </div>
            <fieldset className="audio-cd-settings" disabled={dump.running}>
              <legend>{tr("Audio CDs")}</legend>
              <label><input type="checkbox" checked={dumpOptions.audio_rip_report}
                onChange={e => updateAudioReportPreference("audio_rip_report", e.target.checked)} />
                {tr("Include per-track rip details")}</label>
              <label><input type="checkbox" checked={dumpOptions.audio_ctdb_verify}
                onChange={e => updateAudioReportPreference("audio_ctdb_verify", e.target.checked)} />
                {tr("Verify full audio dumps with CTDB")}</label>
              <label><input type="checkbox" checked={audioCdPreferences.lookupOnOpen}
                onChange={e => updateAudioCdPreferences({ lookupOnOpen: e.target.checked })} />
                {tr("Look up albums when opened")}</label>
              <label><input type="checkbox" checked={audioCdPreferences.frontCover}
                onChange={e => updateAudioCdPreferences({ frontCover: e.target.checked })} />
                {tr("Include front cover art")}</label>
            </fieldset>
            <div className="settings-row">
              <label className="settings-label" htmlFor="xa-extraction">{tr("CD-XA extraction")}</label>
              <select id="xa-extraction" className="settings-input settings-disc-select" value={xaDefault}
                onChange={e => setXaDefault(e.target.value === "ask" ? "ask" : Number(e.target.value) as 0 | 1 | 2)}
                title={tr("Ask when extracting XA files. File content saves user data; Subheader keeps 2336 bytes per sector; Raw keeps all 2352 bytes per sector.")}>
                <option value="ask">{tr("Ask")}</option>
                <option value="0">{tr("File content")}</option>
                <option value="1">{tr("Subheader")}</option>
                <option value="2">{tr("Raw")}</option>
              </select>
            </div>
            <div className="settings-row">
              <span className="settings-label">{tr("Wii U Common Key")}</span>
              <button className="btn-open btn-open-secondary settings-path-btn" onClick={pickWiiuKey}>
                {wiiuKeyPath ? wiiuKeyPath.split("/").pop() : tr("Not set — click to choose")}
              </button>
            </div>
          </section>
          </div>}
          </div>
        </main>
      )}

      {showDamagedReport && (
        <div className="modal-overlay" onClick={() => setShowDamagedReport(false)}>
          <div className="modal damaged-modal" onClick={e => e.stopPropagation()}>
            <div className="modal-header">
              <span className="modal-title">{tr("Damaged sectors")}</span>
              <button className="modal-close" onClick={() => setShowDamagedReport(false)}>✕</button>
            </div>
            <div className="modal-body">
              <div className="damage-map" title={tr("Disc layout — red marks unreadable/missing sectors")}>
                {damageBuckets(240).map((bad, i) => (
                  <span key={i} className={`damage-cell${bad ? " damage-cell--bad" : ""}`} />
                ))}
              </div>
              <div className="damage-summary">{tr("Sectors: {0} · Damaged ranges: {1}", damagedTotal.toLocaleString(), damagedRanges.length.toLocaleString())}{damagedFiles && <> · {tr("Affected files: {0}", damagedFiles.length.toLocaleString())}</>}</div>
              {damagedFiles === null ? (
                <div className="damage-summary">{tr("Scanning files…")}</div>
              ) : damagedFiles.length === 0 ? (
                <div className="damage-summary">{tr("No files fall in the damaged areas (the gaps are outside the filesystem's files).")}</div>
              ) : (
                <div className="damage-list">
                  {damagedFiles.map((f) => (
                    <div
                      key={f.path}
                      className="damage-file"
                      onClick={() => {
                        const dir = f.path.substring(0, f.path.lastIndexOf("/")) || "/";
                        setShowDamagedReport(false);
                        if (imagePath) loadDirectory(imagePath, dir);
                      }}
                      title={tr("Go to folder")}
                    >
                      <span className="damage-file-path">{shownName(f.path)}</span>
                      <span className="damage-file-meta">LBA {f.lba} · {f.size.toLocaleString()} B</span>
                    </div>
                  ))}
                </div>
              )}
            </div>
          </div>
        </div>
      )}

      {showLicenses && (
        <div className="modal-overlay" onClick={() => setShowLicenses(false)}>
          <div className="modal" onClick={e => e.stopPropagation()}>
            <div className="modal-header">
              <span className="modal-title">{tr("Open Source Notices")}</span>
              <button className="modal-close" onClick={() => setShowLicenses(false)}>✕</button>
            </div>
            <div className="modal-body">
              <p className="license-package">{tr("zip — log archive compression")}</p>
              <pre className="license-text">{`The MIT License (MIT)

Copyright (c) 2014 Mathijs van de Nes

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
`}</pre>
              <p className="license-package">{tr("libFLAC — FLAC audio encoding")}</p>
              <pre className="license-text">{`Copyright (C) 2000-2009  Josh Coalson
Copyright (C) 2011-2016  Xiph.Org Foundation

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions
are met:

- Redistributions of source code must retain the above copyright
  notice, this list of conditions and the following disclaimer.

- Redistributions in binary form must reproduce the above copyright
  notice, this list of conditions and the following disclaimer in the
  documentation and/or other materials provided with the distribution.

- Neither the name of the Xiph.org Foundation nor the names of its
  contributors may be used to endorse or promote products derived from
  this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
\`\`AS IS'' AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE FOUNDATION
OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.`}</pre>
              <p className="license-package" style={{ marginTop: "16px" }}>{tr("LAME — MP3 audio encoding")}</p>
              <pre className="license-text">{`Copyright (c) 1999-2011 The L.A.M.E. project

LAME is licensed under the GNU Lesser General Public License (LGPL)
version 2 or later. This application is licensed under GPL v3, which
is compatible with and satisfies the requirements of the LGPL.

Source: https://lame.sourceforge.io`}</pre>
              <p className="license-package" style={{ marginTop: "16px" }}>{tr("chd-rs — CHD (Compressed Hunks of Data) decompression")}</p>
              <pre className="license-text">{`Copyright (c) 2022 Ronny Chan

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions
are met:

1. Redistributions of source code must retain the above copyright
   notice, this list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright
   notice, this list of conditions and the following disclaimer in
   the documentation and/or other materials provided with the
   distribution.

3. Neither the name of the copyright holder nor the names of its
   contributors may be used to endorse or promote products derived
   from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.`}</pre>
              <p className="license-package" style={{ marginTop: "16px" }}>{tr("libflac-sys — Rust bindings for libFLAC")}</p>
              <pre className="license-text">{`Copyright (c) 2020 Matthias Geier. All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions
are met:

1. Redistributions of source code must retain the above copyright
   notice, this list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright
   notice, this list of conditions and the following disclaimer in
   the documentation and/or other materials provided with the
   distribution.

3. Neither the name of the copyright holder nor the names of its
   contributors may be used to endorse or promote products derived
   from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.`}</pre>

              <p className="license-package" style={{ marginTop: "16px" }}>{tr("redumper — disc dumping engine")}</p>
              <pre className="license-text">{`Copyright (c) 2020-2024 superg and contributors.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice,
   this list of conditions and the following disclaimer.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER BE LIABLE FOR ANY
DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES
ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE
POSSIBILITY OF SUCH DAMAGE.

Source: https://github.com/superg/redumper`}</pre>
              <p className="license-package" style={{ marginTop: "16px" }}>{tr("SabreTools.Serialization — format documentation reference")}</p>
              <pre className="license-text">{`Copyright (c) Matt Nadareski and contributors.
Licensed under the GNU Lesser General Public License (LGPL) v2.1 or later.
https://github.com/SabreTools/SabreTools.Serialization

Format documentation for disc image and filesystem types in this project
was cross-referenced against SabreTools.Serialization. No source code
from this project is included; all parsers are independent implementations
derived from the underlying format specifications.`}</pre>

              <p className="license-package" style={{ marginTop: "16px" }}>{tr("Aaru (Aaru.Filesystems, Aaru.Images) — format documentation reference")}</p>
              <pre className="license-text">{`Copyright (c) Natalia Portillo and contributors.
Licensed under the GNU Lesser General Public License (LGPL) v2.1 or later.
https://github.com/aaru-dps/Aaru

Format documentation for disc image and filesystem types in this project
was cross-referenced against Aaru. No source code from this project is
included; all parsers are independent implementations derived from the
underlying format specifications.`}</pre>
            </div>
          </div>
        </div>
      )}

      {showCdemuPrompt && (
        <div className="modal-overlay">
          <div className="modal cdemu-modal" onClick={e => e.stopPropagation()}>
            <div className="modal-header">
              <span className="modal-title">{tr("CDemu Not Installed")}</span>
            </div>
            <div className="modal-body">
              <p>{tr("CDemu is required to mount certain disc image formats on Linux (.cue, .mds, .nrg, and others).")}</p>
              <p>{tr("Would you like to install it now?")}</p>
              {cdemuInstalling && <p className="cdemu-status">{tr("Installing… (a system password prompt may appear)")}</p>}
              {cdemuInstallMsg && (
                <p className={cdemuInstallOk ? "cdemu-status cdemu-ok" : "cdemu-status cdemu-err"}>{localizeMessage(cdemuInstallMsg)}</p>
              )}
            </div>
            <div className="modal-footer">
              {!cdemuInstallOk && (
                <button className="btn-open" onClick={installCdemu} disabled={cdemuInstalling}>
                  {cdemuInstalling ? tr("Installing…") : tr("Install")}
                </button>
              )}
              <button className="btn-open btn-open-secondary" onClick={() => setShowCdemuPrompt(false)}>
                {cdemuInstallOk ? tr("Done") : tr("Not Now")}
              </button>
            </div>
          </div>
        </div>
      )}

      {wiiuBatchPaths && (
        <div className="modal-overlay" onClick={() => setWiiuBatchPaths(null)}>
          <div className="modal conv-modal" onClick={e => e.stopPropagation()}>
            <div className="modal-header">
              <span className="modal-title">{tr("Convert {0} Wii U images", wiiuBatchPaths.length)}</span>
              <button className="modal-close" onClick={() => setWiiuBatchPaths(null)}>✕</button>
            </div>
            {(() => {
              // Hide a target format if every dropped file is already in it —
              // converting a file to its own format is a no-op. So an all-.wux
              // batch hides "Compressed .wux", an all-.wud batch hides "Raw .wud", etc.
              const allWud = wiiuBatchPaths.every(p => /\.wud$/i.test(p));
              const allIso = wiiuBatchPaths.every(p => /\.iso$/i.test(p));
              const allWux = wiiuBatchPaths.every(p => /\.wux$/i.test(p));
              return (
                <div className="modal-body">
                  <div style={{ fontSize: 13, marginBottom: 12, opacity: 0.85 }}>{tr("Choose the output format. You'll pick an output folder next.")}</div>
                  <div style={{ display: "flex", gap: 8, marginBottom: allWux ? 0 : 12, justifyContent: "center" }}>
                    {!allWud && <button className="btn-open" onClick={() => runWiiuBatch("wud")}>{tr("Raw .wud")}</button>}
                    {!allIso && <button className="btn-open" onClick={() => runWiiuBatch("iso")}>{tr("Raw .iso")}</button>}
                    {!allWux && <button className="btn-open" onClick={() => runWiiuBatch("wux")}>{tr("Compressed .wux")}</button>}
                  </div>
                  {!allWux && (
                    <label style={{ display: "flex", alignItems: "center", justifyContent: "center", gap: 6, cursor: "pointer", fontSize: 12, opacity: 0.85 }}>
                      <input
                        type="checkbox"
                        checked={wiiuBatchVerify}
                        onChange={e => setWiiuBatchVerify(e.target.checked)}
                      />{tr("Verify after compress (.wux only)")}</label>
                  )}
                </div>
              );
            })()}
            <div className="modal-footer">
              <button className="btn-open btn-open-secondary" onClick={() => setWiiuBatchPaths(null)}>{tr("Cancel")}</button>
            </div>
          </div>
        </div>
      )}

      {showBatch && (
        <div className="modal-overlay" onClick={() => { if (!convRunning) setShowBatch(false); }}>
          <div className="modal batch-modal" onClick={e => e.stopPropagation()}>
            <div className="modal-header">
              <span className="modal-title">{tr("Batch Convert")}</span>
              {!convRunning && <button className="modal-close" onClick={() => setShowBatch(false)}>✕</button>}
            </div>
            <div className="modal-body">
              {/* This is the source control, not a hint above one. A separate
                  "Source" row could only ever hold one path, and the window is
                  more useful gathering several folders a drag at a time. */}
              <div
                className={`batch-drop${batchDragOver ? " batch-drop--over" : ""}${batchSrcs.length ? " batch-drop--filled" : ""}`}
                onClick={() => { if (!convRunning) void pickBatchFolder("src"); }}
              >
                {batchSrcs.length === 0 ? (
                  tr("Drop folders, images or cue sheets here to convert them")
                ) : (
                  <div className="batch-sources">
                    {batchSrcs.map((path) => (
                      <div key={path} className="batch-source" title={path}>
                        <span className="batch-source-path">{path}</span>
                        <button
                          className="batch-source-x"
                          disabled={convRunning}
                          title={tr("Remove")}
                          onClick={(e) => { e.stopPropagation(); removeBatchSource(path); }}
                        >✕</button>
                      </div>
                    ))}
                    <div className="batch-source-add">{tr("Drop more, or click to add")}</div>
                  </div>
                )}
              </div>

              {([
                ["Output folder", batchOut, "out", "Where converted images are written"],
                ["Keys folder (PS3)", batchKeys, "keys", "PS3 keys: .ird, .dkey or .key. Matched by file name, or by the title ID inside an IRD when the names differ. Wii U repackaging needs no key."],
              ] as const).map(([label, value, which, help]) => (
                <div key={which} className="batch-row" title={help}>
                  <span className="batch-label">{localizeMessage(label)}</span>
                  <span className="batch-path">{value || <em>{tr("not set")}</em>}</span>
                  <button className="btn-open btn-open-secondary" disabled={convRunning}
                    onClick={() => pickBatchFolder(which)}>{tr("Choose…")}</button>
                </div>
              ))}

              {/* Auto is what the window used to do implicitly, and stays the
                  default: every image goes to whatever its uncompressed form is.
                  The named targets are for going the other way, or for forcing
                  one output format across a mixed folder. */}
              <div className="batch-row" title={tr("What each image is converted into")}>
                <span className="batch-label">{tr("Convert to")}</span>
                <select className="batch-select" value={batchTarget} disabled={convRunning}
                  onChange={(e) => {
                    setBatchTarget(e.target.value);
                    localStorage.setItem("batchTarget", e.target.value);
                    void scanBatch(batchSrcs, batchOut, batchKeys, batchRecursive, batchConflict, e.target.value);
                  }}>
                  <option value="auto">{tr("Auto (uncompress, or PS3 decrypt)")}</option>
                  <option value="iso">ISO</option>
                  <option value="cso">{tr("CSO (compressed ISO, deflate)")}</option>
                  <option value="zso">{tr("ZSO (compressed ISO, LZ4)")}</option>
                  <option value="wux">{tr("WUX (compressed Wii U)")}</option>
                  <option value="merge">{tr("CUE/BIN: one BIN, tracks indexed (also extracts CHD)")}</option>
                  <option value="split">{tr("CUE/BIN: one BIN per track (also extracts CHD)")}</option>
                </select>
              </div>

              <div className="batch-row">
                <span className="batch-label">{tr("Options")}</span>
                <label className="settings-radio">
                  <input type="checkbox" checked={batchRecursive} disabled={convRunning}
                    onChange={(e) => { setBatchRecursive(e.target.checked); void scanBatch(batchSrcs, batchOut, batchKeys, e.target.checked); }} />{tr("Include subfolders")}</label>
              </div>

              <div className="batch-row">
                <span className="batch-label">{tr("If output exists")}</span>
                <div className="settings-radio-group">
                  {(["rename", "skip", "overwrite"] as const).map((c) => (
                    <label key={c} className="settings-radio">
                      <input type="radio" name="batchConflict" checked={batchConflict === c} disabled={convRunning}
                        onChange={() => { setBatchConflict(c); void scanBatch(batchSrcs, batchOut, batchKeys, batchRecursive, c); }} />
                      {c === "rename" ? tr("Rename") : c === "skip" ? tr("Skip") : tr("Overwrite")}
                    </label>
                  ))}
                </div>
              </div>

              {batchError && <div className="error" style={{ margin: "8px 0" }}>{localizeMessage(batchError)}</div>}
              {batchScanning && <div className="batch-summary">{tr("Scanning…")}</div>}

              {batchPlan && !batchScanning && (() => {
                const runnable = batchPlan.items.filter(i => !i.problem).length;
                const short = batchPlan.free_space > 0 && batchPlan.bytes_needed > batchPlan.free_space;
                return (
                  <>
                    <div className="batch-summary">{tr("Images found: {0} — Ready to convert: {1}", batchPlan.items.length, runnable)}</div>
                    {(batchPlan.missing_keys > 0 || batchPlan.conflicts > 0 || short) && (
                      <div className="batch-warn">
                        {batchPlan.missing_keys > 0 && <div>{tr("⚠ {0} without a key — set a keys folder, or they will be skipped", batchPlan.missing_keys)}</div>}
                        {batchPlan.conflicts > 0 && <div>{tr("⚠ {0} would replace an existing file", batchPlan.conflicts)}</div>}
                        {short && <div>{tr("⚠ Needs {0}, only {1} free", fmtBytes(batchPlan.bytes_needed), fmtBytes(batchPlan.free_space))}</div>}
                      </div>
                    )}
                    <div className="batch-list">
                      {batchPlan.items.map((i) => (
                        <div key={i.path} className={`batch-item${i.problem ? " batch-item--skip" : ""}`}>
                          <span className="batch-item-op">{i.op}</span>
                          <span className="batch-item-name" title={i.path}>{i.name}</span>
                          <span className="batch-item-note">
                            {i.problem ?? (i.key_path ? tr("key: {0}", i.key_path.split(/[/\\]/).pop()) : fmtBytes(i.out_size))}
                          </span>
                        </div>
                      ))}
                    </div>
                  </>
                );
              })()}

              {batchSummary && (
                <div className={`batch-result${batchSummary.failed ? " batch-result--bad" : ""}`}>
                  {localizeMessage(batchSummary.text)}
                </div>
              )}
            </div>
            <div className="modal-footer" style={{ display: "flex", gap: 8, justifyContent: "flex-end" }}>
              {batchLog.length > 0 && (
                <button className="btn-open btn-open-secondary"
                  onClick={() => navigator.clipboard.writeText(batchLog.join("\n"))}>{tr("Copy log")}</button>
              )}
              {!convRunning && (batchSrcs.length || batchOut || batchKeys || batchPlan || batchSummary) && (
                <button className="btn-open btn-open-secondary" onClick={clearBatch}>{tr("Clear")}</button>
              )}
              {convRunning ? (
                <button className="btn-open btn-open-secondary" onClick={cancelConversion} disabled={convCancelling}>
                  {convCancelling ? tr("Cancelling…") : tr("Cancel")}
                </button>
              ) : (
                <button className="btn-open" disabled={batchScanning || !batchPlan || batchPlan.items.every(i => i.problem)}
                  onClick={startBatch}>{tr("Start")}</button>
              )}
            </div>
          </div>
        </div>
      )}

      {showBatchExtract && (
        <div className="modal-overlay" onClick={() => { if (!bxRunning) setShowBatchExtract(false); }}>
          <div className="modal batch-modal" onClick={(e) => e.stopPropagation()}>
            <div className="modal-header">
              <span className="modal-title">{tr("Batch Extract")}</span>
              {!bxRunning && <button className="modal-close" onClick={() => setShowBatchExtract(false)}>✕</button>}
            </div>
            <div className="modal-body">
              <div
                className={`batch-drop${batchDragOver ? " batch-drop--over" : ""}${bxSrcs.length ? " batch-drop--filled" : ""}`}
                onClick={() => { if (!bxRunning) void pickBxFolder("src"); }}
              >
                {bxSrcs.length === 0 ? (
                  tr("Drop folders or disc images here to extract them")
                ) : (
                  <div className="batch-sources">
                    {bxSrcs.map((path) => (
                      <div key={path} className="batch-source" title={path}>
                        <span className="batch-source-path">{path}</span>
                        <button
                          className="batch-source-x"
                          disabled={bxRunning}
                          title={tr("Remove")}
                          onClick={(e) => { e.stopPropagation(); removeBxSource(path); }}
                        >✕</button>
                      </div>
                    ))}
                    <div className="batch-source-add">{tr("Drop more, or click to add")}</div>
                  </div>
                )}
              </div>

              {([
                ["Output folder", bxOut, "out", "Each disc gets its own folder in here"],
              ] as const).map(([label, value, which, help]) => (
                <div key={which} className="batch-row" title={help}>
                  <span className="batch-label">{localizeMessage(label)}</span>
                  <span className="batch-path">{value || <em>{tr("not set")}</em>}</span>
                  <button className="btn-open btn-open-secondary" disabled={bxRunning}
                    onClick={() => pickBxFolder(which)}>{tr("Choose…")}</button>
                </div>
              ))}

              <div className="batch-row" title={tr("Audio tracks are written beside the disc's files, in an Audio Tracks folder")}>
                <span className="batch-label">{tr("Take")}</span>
                <div className="settings-radio-group">
                  {([["with", "Files and audio"], ["none", "Files only"], ["only", "Audio only"]] as const).map(([v, label]) => (
                    <label key={v} className="settings-radio">
                      <input type="radio" name="bxAudio" checked={bxAudio === v} disabled={bxRunning}
                        onChange={() => { setBxAudio(v); void scanBx(bxSrcs, bxOut, bxRecursive, bxConflict, v); }} />
                      {localizeMessage(label)}
                    </label>
                  ))}
                </div>
              </div>

              <div className="batch-row">
                <span className="batch-label">{tr("Options")}</span>
                <label className="settings-radio">
                  <input type="checkbox" checked={bxRecursive} disabled={bxRunning}
                    onChange={(e) => { setBxRecursive(e.target.checked); void scanBx(bxSrcs, bxOut, e.target.checked); }} />{tr("Include subfolders")}</label>
              </div>

              <div className="batch-row">
                <span className="batch-label">{tr("If output exists")}</span>
                <div className="settings-radio-group">
                  {(["rename", "skip", "overwrite"] as const).map((c) => (
                    <label key={c} className="settings-radio">
                      <input type="radio" name="bxConflict" checked={bxConflict === c} disabled={bxRunning}
                        onChange={() => { setBxConflict(c); void scanBx(bxSrcs, bxOut, bxRecursive, c); }} />
                      {c === "rename" ? tr("Rename") : c === "skip" ? tr("Skip") : tr("Overwrite")}
                    </label>
                  ))}
                </div>
              </div>

              {bxError && <div className="error" style={{ margin: "8px 0" }}>{localizeMessage(bxError)}</div>}
              {bxScanning && <div className="batch-summary">{tr("Scanning…")}</div>}

              {bxPlan && !bxScanning && (() => {
                const runnable = bxPlan.items.filter((i) => !i.problem).length;
                const short = bxPlan.free_space > 0 && bxPlan.bytes_needed > bxPlan.free_space;
                return (
                  <>
                    <div className="batch-summary">{tr("Discs found: {0} — Ready to extract: {1}", bxPlan.items.length, runnable)}</div>
                    {(bxPlan.conflicts > 0 || short) && (
                      <div className="batch-warn">
                        {bxPlan.conflicts > 0 && <div>{tr("⚠ {0} would land on an existing folder", bxPlan.conflicts)}</div>}
                        {short && <div>{tr("⚠ About {0} to write, only {1} free", fmtBytes(bxPlan.bytes_needed), fmtBytes(bxPlan.free_space))}</div>}
                      </div>
                    )}
                    <div className="batch-list">
                      {bxPlan.items.map((i) => {
                        const targets = distinctFilesystems(i.filesystems);
                        const parts = [
                          ...(bxAudio === "only" ? [] : targets.map((t) => t.name)),
                          ...(bxAudio !== "none" && i.audio_tracks.length
                            ? [`${i.audio_tracks.length} audio`] : []),
                        ];
                        return (
                          <div key={i.path} className={`batch-item${i.problem ? " batch-item--skip" : ""}`}>
                            <span className="batch-item-op">{parts.join(" + ") || tr("nothing")}</span>
                            <span className="batch-item-name" title={i.path}>{i.name}</span>
                            <span className="batch-item-note">
                              {i.problem ?? i.dest_path.split(/[/\\]/).pop()}
                            </span>
                          </div>
                        );
                      })}
                    </div>
                  </>
                );
              })()}

              {bxRunning && <div className="batch-summary">{localizeMessage(bxStatus) || tr("Working…")}</div>}
              {bxSummary && (
                <div className={`batch-result${bxSummary.failed ? " batch-result--bad" : ""}`}>
                  {localizeMessage(bxSummary.text)}
                </div>
              )}
            </div>
            <div className="modal-footer" style={{ display: "flex", gap: 8, justifyContent: "flex-end" }}>
              {bxLog.length > 0 && (
                <button className="btn-open btn-open-secondary"
                  onClick={() => navigator.clipboard.writeText(bxLog.join("\n"))}>{tr("Copy log")}</button>
              )}
              {!bxRunning && (bxSrcs.length || bxOut || bxPlan || bxSummary) && (
                <button className="btn-open btn-open-secondary" onClick={clearBx}>{tr("Clear")}</button>
              )}
              {bxRunning ? (
                <button className="btn-open btn-open-secondary"
                  onClick={() => { bxCancelRef.current = true; extractCancelRef.current = true; void invoke("extract_cancel").catch(() => {}); }}>{tr("Cancel")}</button>
              ) : (
                <button className="btn-open" disabled={bxScanning || !bxPlan || bxPlan.items.every((i) => i.problem)}
                  onClick={startBx}>{tr("Start")}</button>
              )}
            </div>
          </div>
        </div>
      )}

      {showConvModal && (
        <div className="modal-overlay" onClick={() => { if (!convRunning) setShowConvModal(false); }}>
          <div className="modal conv-modal" onClick={e => e.stopPropagation()}>
            <div className="modal-header">
              <span className="modal-title">{tr("Image Conversion")}</span>
              {!convRunning && <button className="modal-close" onClick={() => setShowConvModal(false)}>✕</button>}
            </div>
            <div className="modal-body" ref={convListRef}>
              {convJobs.map((j, i) => {
                const pct = j.total > 0 ? Math.floor((j.done / j.total) * 100) : 0;
                const label = j.status === "error" ? "Failed"
                  : j.status === "done" ? "Done"
                  : j.status === "running" ? `${pct}%` : "Queued";
                return (
                  <div key={i} data-job={i} style={{ display: "flex", flexDirection: "column", gap: 4, marginBottom: 12 }}>
                    <div style={{ display: "flex", justifyContent: "space-between", gap: 12, fontSize: 13 }}>
                      <span style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                        {j.kind === "ps3" ? (j.encrypt ? tr("Encrypt") : tr("Decrypt"))
                          : j.kind === "tocso" || j.kind === "tozso" ? tr("Compress")
                          : j.kind === "toraw" ? tr("Convert")
                          : j.kind === "toiso" ? tr("Convert")
                          : j.kind === "merge" ? tr("Merge")
                          : j.kind === "split" ? tr("Split")
                          : j.kind === "chdcue" || j.kind === "chdsplit" ? tr("Extract")
                          : j.kind === "wux" ? tr("Compress")
                          : tr("Convert")}: {j.name}
                      </span>
                      <span style={{ flexShrink: 0, opacity: 0.8 }}>{localizeMessage(label)}</span>
                    </div>
                    <div style={{ height: 6, background: "rgba(127,127,127,0.3)", borderRadius: 3, overflow: "hidden" }}>
                      <div style={{
                        height: "100%",
                        width: `${j.status === "done" ? 100 : pct}%`,
                        background: j.status === "error" ? "#d9534f" : "#4caf50",
                        transition: "width 0.2s",
                      }} />
                    </div>
                    {j.status === "error" && j.error && (
                      <div style={{ fontSize: 12, color: "#d9534f" }}>{localizeMessage(j.error)}</div>
                    )}
                    {j.status === "done" && (
                      <div style={{ fontSize: 12, opacity: 0.7, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                        → {j.outPath.split(/[/\\]/).pop()}
                      </div>
                    )}
                  </div>
                );
              })}
            </div>
            <div className="modal-footer">
              {convRunning ? (
                <button
                  className="btn-open btn-open-secondary"
                  onClick={cancelConversion}
                  disabled={convCancelling}
                >
                  {convCancelling ? tr("Cancelling…") : tr("Cancel")}
                </button>
              ) : (
                <button className="btn-open btn-open-secondary" onClick={() => setShowConvModal(false)}>{tr("Close")}</button>
              )}
            </div>
          </div>
        </div>
      )}

      {showExtractModal && (
        <div className="modal-overlay" onClick={() => { if (!extractRunning) setShowExtractModal(false); }}>
          <div className={`modal conv-modal extract-modal${extractFailures ? " extract-modal--failed" : ""}`} onClick={e => e.stopPropagation()}>
            <div className="modal-header" style={{ display: "flex", justifyContent: "center", alignItems: "center", gap: 10, borderBottom: extractDone ? "none" : undefined }}>
              <span className="modal-title">{extractFailures ? tr("Finished with errors") : extractDone ? tr("Finished") : tr("Extracting")}</span>
              {!extractDone && !extractFailures && <span className="extract-spinner" />}
            </div>
            {extractFailures && (
              <>
                <div className="modal-body">
                  <div className="damage-summary">{tr("Files that could not be extracted: {0}", extractFailures.failed_count.toLocaleString())}</div>
                  <div className="damage-list">
                    {extractFailures.failed.map((f, i) => (
                      <div key={i} className="extract-failure">
                        <span className="damage-file-path">{shownName(f.path)}</span>
                        <span className="extract-failure-reason">{localizeMessage(f.error)}</span>
                      </div>
                    ))}
                    {extractFailures.failed_count > extractFailures.failed.length && (
                      <div className="extract-failure">+ {(extractFailures.failed_count - extractFailures.failed.length).toLocaleString()}</div>
                    )}
                  </div>
                </div>
                <div className="modal-footer">
                  <button className="btn-open btn-open-secondary"
                    onClick={() => navigator.clipboard.writeText(extractFailures.failed.map(f => `${shownName(f.path)}\t${f.error}`).join("\n"))}>{tr("Copy log")}</button>
                  <button className="btn-open" onClick={() => setShowExtractModal(false)}>{tr("Close")}</button>
                </div>
              </>
            )}
            {!extractDone && extractStatus && (
              <div className="extract-status">{localizeMessage(extractStatus)}</div>
            )}
            {extractRunning && extractCancellable && (
              <div className="modal-footer">
                <button className="btn-open btn-open-secondary" onClick={cancelExtraction} disabled={extractCancelling}>
                  {extractCancelling ? tr("Cancelling…") : tr("Cancel")}
                </button>
              </div>
            )}
          </div>
        </div>
      )}

      {xaPrompt && (
        <div className="modal-overlay" onClick={() => setXaPrompt(null)}>
          <div className="modal conv-modal" onClick={(e) => e.stopPropagation()}>
            <div className="modal-header" style={{ display: "flex", justifyContent: "center", alignItems: "center" }}>
              <span className="modal-title">{tr("CD-XA files found")}</span>
            </div>
            <div className="modal-body" style={{ textAlign: "left" }}>{tr("CD-ROM XA streaming files found: {0}. Choose how to save them. Other files are unaffected.", xaPrompt.count.toLocaleString())}<div className="xa-choices">
                {([
                  ["File content", "Each sector's user data — 2048 bytes from Form 1 sectors, 2324 from Form 2. Reproduces the file exactly; video comes out as a playable MPEG stream.", 0],
                  ["Keep subheader", "A flat 2336 bytes per sector, retaining the subheader and EDC. XA-ADPCM audio needs the subheader's channel and coding bytes; also what dumpsxiso produces.", 1],
                  ["Raw sectors", "Whole 2352-byte sectors, sync and header included. This is what Windows returns for a Form 2 file, so use it to byte-match a copy made through a CD drive or emulator.", 2],
                ] as [string, string, number][]).map(([label, desc, mode]) => (
                  <button key={mode} className="xa-choice" onClick={() => {
                    const p = xaPrompt;
                    if (xaRemember) setXaDefault(mode as 0 | 1 | 2);
                    setXaPrompt(null);
                    p.run(mode);
                  }}>
                    <span className="xa-choice-label">{localizeMessage(label)}{mode === 0 ? tr(" (recommended)") : ""}</span>
                    <span className="xa-choice-desc">{tr(desc)}</span>
                  </button>
                ))}
              </div>
            </div>
            <div className="modal-footer" style={{ justifyContent: "center", alignItems: "center", gap: 16 }}>
              <button className="btn-open btn-open-secondary" onClick={() => setXaPrompt(null)}>{tr("Cancel")}</button>
              <label className="empty-notice-skip">
                <input type="checkbox" checked={xaRemember} onChange={(e) => setXaRemember(e.target.checked)} />{tr("Remember this choice")}</label>
            </div>
          </div>
        </div>
      )}

      {missingCueNotice && (
        <div className="modal-overlay" onClick={() => setMissingCueNotice(false)}>
          <div className="modal conv-modal extract-modal" role="dialog" aria-modal="true" aria-labelledby="missing-cue-title"
            onClick={e => e.stopPropagation()} onKeyDown={e => {
              if (e.key === "Escape") { e.stopPropagation(); setMissingCueNotice(false); }
            }}>
            <div className="modal-header">
              <span className="modal-title" id="missing-cue-title">{tr("No corresponding .cue is found.")}</span>
            </div>
            <div className="modal-footer">
              <button autoFocus className="btn-open" onClick={() => setMissingCueNotice(false)}>{tr("Close")}</button>
            </div>
          </div>
        </div>
      )}

      {emptyFileNotice && (
        <div className="modal-overlay" onClick={() => setEmptyFileNotice(null)}>
          <div className="modal conv-modal" onClick={e => e.stopPropagation()}>
            <div className="modal-header" style={{ display: "flex", justifyContent: "center", alignItems: "center" }}>
              <span className="modal-title">{tr("Empty file")}</span>
            </div>
            <div className="modal-body">
              {tr("{0} holds 0 bytes on the disc, so the saved file is empty.", shownName(emptyFileNotice))}<br />{tr("This is how it was mastered — not a damaged or failed download.")}</div>
            <div className="modal-footer" style={{ justifyContent: "center", alignItems: "center", gap: 16 }}>
              <button className="btn-open" onClick={() => setEmptyFileNotice(null)}>{tr("CLOSE")}</button>
              <label className="empty-notice-skip">
                <input
                  type="checkbox"
                  checked={skipEmptyFileNotice}
                  onChange={(e) => {
                    setSkipEmptyFileNotice(e.target.checked);
                    localStorage.setItem("skipEmptyFileNotice", String(e.target.checked));
                  }}
                />{tr("Don't remind me again.")}</label>
            </div>
          </div>
        </div>
      )}

      {dateReport && (
        <div className="modal-overlay" onClick={() => { if (dateReport !== "loading") setDateReport(null); }}>
          <div className="modal conv-modal" onClick={e => e.stopPropagation()}>
            <div className="modal-header" style={{ display: "flex", justifyContent: "center", alignItems: "center", gap: 10 }}>
              <span className="modal-title">{dateReport === "loading" ? tr("Scanning dates") : tr("Dates & Times")}</span>
              {dateReport === "loading" && <span className="extract-spinner" />}
            </div>
            {dateReport !== "loading" && (
              <>
                <div className="modal-body date-report">
                  <div title={tr("Dates without timezone offsets are compared as recorded local times.")}><span className="date-report-label">{tr("Absolute latest date")}</span><strong>{dateReport.absolute_latest_date || tr("Not recorded")}</strong></div>
                  {dateReport.absolute_latest_sources.length > 0 && <div><span className="date-report-label">{tr("Sources")}</span>{dateReport.absolute_latest_sources.map(source => tr(source)).join(", ")}</div>}
                  <div><span className="date-report-label">{tr("Latest file date")}</span>{dateReport.latest_file_date || tr("Not recorded")}</div>
                  {dateReport.latest_file_path && <div><span className="date-report-label">&nbsp;</span><span className="date-report-path">{dateReport.latest_file_path}</span></div>}
                  <div><span className="date-report-label">{tr("Latest directory date")}</span>{dateReport.latest_directory_date || tr("Not recorded")}</div>
                  {dateReport.latest_directory_path && <div><span className="date-report-label">&nbsp;</span><span className="date-report-path">{dateReport.latest_directory_path}</span></div>}
                  <div><span className="date-report-label">{tr("PVD creation date")}</span>{dateReport.pvd_created || tr("Not recorded")}</div>
                  <div><span className="date-report-label">{tr("PVD modification date")}</span>{dateReport.pvd_modified || tr("Not recorded")}</div>
                  <div><span className="date-report-label">{tr("Entries scanned")}</span>{dateReport.entries_scanned.toLocaleString()}</div>
                </div>
                <div className="modal-footer" style={{ justifyContent: "center" }}>
                  <button className="btn-open" onClick={() => setDateReport(null)}>{tr("CLOSE")}</button>
                </div>
              </>
            )}
          </div>
        </div>
      )}

      {audioCd.dialogs}
      {skeletonImagePath && <CreateSkeleton imagePath={skeletonImagePath} source={redumperSource} externalPath={redumperExternalPath} onClose={() => setSkeletonImagePath(null)} />}
      {entryTool && <EntryTools request={entryTool} onClose={() => setEntryTool(null)} />}
      {discInfoPath && <DiscInfo imagePath={discInfoPath} onClose={() => setDiscInfoPath(null)} />}

      {ctxMenu && (
        <div
          className="context-overlay"
          onClick={() => setCtxMenu(null)}
          onContextMenu={(e) => { e.preventDefault(); setCtxMenu(null); }}
        >
          <div className="context-menu" style={{ left: ctxMenu.x, top: ctxMenu.y }} onClick={(e) => e.stopPropagation()}>
            {ctxMenu.items.map((item) => (
              <button
                key={localizeMessage(item.label)}
                className="context-menu-item"
                title={localizeMessage(item.title)}
                onClick={() => { setCtxMenu(null); item.run(); }}
              >
                <span className="context-menu-icon"><Icon name={item.icon ?? "download"} /></span> {localizeMessage(item.label)}
              </button>
            ))}
          </div>
        </div>
      )}

      <DumpView visible={!showSettings && workspaceMode === "dump"} actionsTarget={dumpActionsTarget} ejectIcon={<Icon name="eject" />} refreshIcon={<Icon name="refresh" />} folderIcon={<Icon name="folder-open" />} controller={dump} preferredDrive={browseDrive} onDriveChange={setDumpSelectedDrive}
        source={redumperSource} externalPath={redumperExternalPath} options={dumpOptions} audioFormat={audioFormat} gapMode={gapMode}
        browseBusy={extractRunning || audioLoading !== null || dateReport === "loading"}
        beforeStart={() => { if (physicalDiscActive) { closePlayer(); closePhysicalDiscView(); } }}
        browseImage={openImageAtPath} />
      <div className="browse-workspace" hidden={showSettings || workspaceMode !== "browse"}>
      {emulatedDrives.length > 0 && (
        <div className="emulated-drives-bar">
          {emulatedDrives.map(drive => (
            <div key={drive.slot} className="emulated-drive-item">
              <span className="emulated-drive-device">{drive.device}</span>
              <span className="emulated-drive-name">{drive.image_path.split("/").pop()}</span>
              <button className="btn-eject-emulated" onClick={() => ejectEmulatedDrive(drive.slot)} title={tr("Unload virtual drive")}>⏏</button>
            </div>
          ))}
        </div>
      )}

      {(imagePath || viewMode === "empty-drive") && (
        <div className="breadcrumb">
          {breadcrumbs.map((crumb, i) => (
            <span key={crumb.path}>
              {i > 0 && <span className="breadcrumb-sep">›</span>}
              <span
                className={`breadcrumb-item ${i === breadcrumbs.length - 1 ? "breadcrumb-item--active" : ""}`}
                onClick={() => imagePath && i < breadcrumbs.length - 1 && loadDirectory(imagePath, crumb.path)}
              >{crumb.label}</span>
            </span>
          ))}
          {signatureStatus && (() => {
            const [label, counts] = signatureStatus.split("|");
            const tip = label === "Signed"
              ? `This 3DO disc's RSA signature verifies against the retail key.${counts
                  ? ` ${counts} signed payloads (OS, boot code, misc code, splash) also verified.`
                  : ""}`
              : label === "Unsigned"
              ? "This 3DO disc carries a placeholder where its signature should be, so it was never signed."
              : "This 3DO disc has a signature, but it does not verify — the disc was altered after signing, or signed with a different key.";
            return (
              <span
                className={`breadcrumb-signed breadcrumb-signed--${label === "Signed" ? "signed" : label === "Unsigned" ? "unsigned" : "invalid"}`}
                title={localizeMessage(tip)}
              >{localizeMessage(label)}</span>
            );
          })()}
        </div>
      )}

      <div className="main">
        {imagePath && (
          <div className="sidebar" style={{ width: sidebarWidth }}>
            {tree.map((node) => (
              <TreeItem key={node.path} node={node} imagePath={imagePath}
                selectedPath={sidebarPath} selectedFs={activeFilesystem} onSelect={handleTreeSelect}
                onToggle={handleTreeToggle} onNodeContextMenu={handleTreeContextMenu} depth={0}
                volumeLabel={volumeLabel} />
            ))}
          </div>
        )}
        {imagePath && (
          <div
            className="sidebar-resizer"
            onMouseDown={onSidebarResizeStart}
            title={tr("Drag to resize")}
          />
        )}

        <div className="content-col">
        {(viewMode === "filesystem" ? entries.length > 0 : audioEntries.length > 0) && (
          <div className="table-head-wrap" ref={headWrapRef}>
            <table className={`file-table${showSelect ? "" : " file-table--nosel"}`} style={{ tableLayout: "fixed" }}>
              <colgroup>
                {/* Name is left unsized so it takes whatever is left over. With
                    table-layout:fixed a table wider than its columns hands the
                    surplus to every column in proportion, which inflated Size
                    and left a long tail of empty Modified before the download
                    arrow. Only the flexible column should grow. */}
                {cols.map((c) => (
                  <col key={c.key} style={c.key === "name" ? undefined : { width: colWidths[c.key] }} />
                ))}
              </colgroup>
              <thead>
                <tr>
                  {cols.map((c) => (
                    <th key={c.key} className={`col-${c.key}`}>
                      {c.key !== "save" && <span className="th-label">{localizeMessage(c.label)}</span>}
                      {/* Holds the width the row save buttons occupy, so the
                          select-all box lands directly above the row boxes. */}
                      {c.key === "save" && viewMode === "filesystem" && showSelect && (
                        <span className="th-save-spacer" aria-hidden="true" />
                      )}
                      {c.key === "save" && viewMode === "filesystem" && showSelect && (
                        <input
                          type="checkbox"
                          className="row-check"
                          title={tr("Select all")}
                          checked={entries.length > 0 && selected.size === entries.length}
                          onChange={(e) => setSelected(e.target.checked ? new Set(entries.map((en) => en.name)) : new Set())}
                        />
                      )}
                      {c.key !== "name" && (
                        <div className="resize-handle" onMouseDown={(e) => onResizeStart(c.key, e)} />
                      )}
                    </th>
                  ))}
                </tr>
              </thead>
            </table>
          </div>
        )}
        <div className="content" ref={contentRef}>
          {warn && <div className="warn">{localizeMessage(warn)}</div>}
          {folderDamage && viewMode === "filesystem" &&
            <div className="warn" title={folderDamage}>{tr("This folder is damaged. Only the part that could be read is shown.")}</div>}
          {unlistedFolders.length > 0 && viewMode === "filesystem" && currentPath === "/" && viewTrack(activeFilesystem) === null &&
            <div className="warn">
              {tr("Folders this disc does not list in its normal view: {0}", unlistedFolders.length)}
              <div className="unlisted-folders">
                {unlistedFolders.map((path) => (
                  <button key={path} onClick={() => imagePath && loadDirectory(imagePath, path, "ISO 9660", "ISO 9660")}>{path}</button>
                ))}
              </div>
            </div>}
          {error && <div className="error">{localizeMessage(error)}</div>}

          {showLaunch && <LaunchScreen
            onBrowseImage={() => { setShowTools(false); void openImage(); }}
            onBrowseDrive={async drive => { setShowTools(false); await selectDrive(drive); }}
            onDump={enterDumpMode} driveBusy={dump.running}
            settings={<button ref={settingsGearRef} className="launch-icon" title={tr("Settings")} aria-label={tr("Settings")}
              onClick={() => { setSettingsTab("general"); setShowTools(false); setShowSettings(true); }}>{settingsIcon}</button>}
            tools={toolsControl} logo={appIcon} donationUrl={DONATION_URL}
            availableUpdateVersion={availableUpdate?.version ?? null}
            installingUpdate={installingUpdate}
            updatePhase={updatePhase}
            onInstallUpdate={installAvailableUpdate}
          />}

          {viewMode === "empty-drive" && emptyDriveName && (
            <div className="empty-state">
              <div className="empty-icon"><Icon name="disc-data" /></div>
              <p>{tr("Optical disc drive is empty")}</p>
              <span className="empty-drive-name">{emptyDriveName}</span>
            </div>
          )}

          {(viewMode === "filesystem" ? entries.length > 0 : audioEntries.length > 0) && (
            <table className={`file-table${showSelect ? "" : " file-table--nosel"}`} style={{ tableLayout: "fixed" }}>
              <colgroup>
                {/* Name is left unsized so it takes whatever is left over. With
                    table-layout:fixed a table wider than its columns hands the
                    surplus to every column in proportion, which inflated Size
                    and left a long tail of empty Modified before the download
                    arrow. Only the flexible column should grow. */}
                {cols.map((c) => (
                  <col key={c.key} style={c.key === "name" ? undefined : { width: colWidths[c.key] }} />
                ))}
              </colgroup>
              <tbody>
                {viewMode === "audio"
                  ? audioEntries.map((entry) => (
                      <tr
                        key={entry.track_number}
                        className={entry.is_data ? "row-data" : "row-audio"}
                        onContextMenu={(e) => { if (!entry.is_data) openDownloadMenu(e, [
                          { label: "Download", run: () => saveAudioTrack(entry) },
                          { label: "Copy name", run: () => { navigator.clipboard?.writeText(cdTextTitle(entry.track_number) ?? entry.name); } },
                        ]); }}
                        onDoubleClick={() => {
                          if (!entry.is_data || !imagePath) return;
                          const fs = firstBrowsableFs(trackFilesystems(discFilesystems, entry.track_number)) || undefined;
                          loadDirectory(imagePath, "/", fs, fs);
                        }}
                      >
                        <td className="col-name">
                          {entry.is_data ? (
                            <span className="entry-icon"><Icon name="disc" /></span>
                          ) : (
                            <button
                              className={`btn-play${playingTrack === entry.track_number ? " btn-play--active" : ""}`}
                              title={audioLoading === entry.track_number ? tr("Loading…")
                                : playingTrack === entry.track_number && isPlaying ? tr("Pause") : tr("Play")}
                              // The row for the track already loaded is the same
                              // control as the transport's: pressing it again
                              // pauses rather than restarting the track.
                              onClick={() => (playingTrack === entry.track_number ? togglePlay() : playTrack(entry))}
                              disabled={audioLoading !== null}
                            >{audioLoading === entry.track_number ? "…"
                              : <Icon name={playingTrack === entry.track_number && isPlaying ? "pause" : "play"} />}</button>
                          )}
                          {entry.is_data ? entry.name : (cdTextTitle(entry.track_number) ?? entry.name)}
                        </td>
                        <td className="col-size">{entry.is_data ? formatSize(entry.size_bytes) : formatDuration(entry.num_sectors)}</td>
                        <td className="col-lba">{entry.start_lba.toLocaleString()}</td>
                        <td className="col-modified">{entry.format}</td>
                        {showTrackSave && (
                          <td className="col-save">
                            {entry.is_data
                              ? <button className="btn-save" title={tr("Extract this track's files to a folder")} onClick={() => dumpContents({ track: entry.track_number })}><Icon name="download" /></button>
                              : <button className="btn-save" title={tr("Save audio track")} onClick={() => saveAudioTrack(entry)}><Icon name="download" /></button>}
                          </td>
                        )}
                      </tr>
                    ))
                  : entries.map((entry) => (
                      <tr
                        key={`${entry.lba}-${entry.name}`}
                        className={entry.is_dir ? "row-dir" : "row-file"}
                        onContextMenu={(e) => openDownloadMenu(e, [
                          { label: "Download", run: () => saveEntry(entry) },
                          { label: "Copy name", run: () => { navigator.clipboard?.writeText(entry.name); } },
                          ...entryToolActions(entry),
                          ...(entry.is_xa ? [{
                            label: "Download as XA",
                            title: tr("Keep the 8-byte subheader and EDC (2336 bytes/sector). XA-ADPCM audio needs the subheader's channel and coding bytes; this also matches dumpsxiso."),
                            run: () => saveEntry(entry, 1),
                          }, {
                            label: "Download raw",
                            title: tr("Whole 2352-byte sectors, sync and header included. This is what Windows hands back for a Form 2 file, so use it to byte-match a copy made through a CD drive or emulator."),
                            run: () => saveEntry(entry, 2),
                          }] : []),
                        ])}
                        onDoubleClick={() => {
                          if (!imagePath) return;
                          const { path: entryPath, filesystem } = entryTarget(entry);
                          if (entry.is_dir) {
                            if (filesystem === activeFilesystem || !activeFilesystem) loadDirectory(imagePath, entryPath);
                            else loadDirectory(imagePath, entryPath, "ISO 9660", "ISO 9660");
                          } else if (isNestedImage(entry.name)) {
                            setStatusText(`Extracting ${shownName(entry.name)}…`);
                            invoke<string>("extract_nested_image", { imagePath, filePath: entryPath, filesystem: activeFilesystem || null })
                              .then((tempPath) => openImageAtPath(tempPath))
                              .catch((e) => setStatusText(String(e)));
                          } else if (isPreviewable(entry.name)) {
                            setStatusText(`Opening ${shownName(entry.name)}…`);
                            invoke("open_file_preview", { imagePath, filePath: entryPath, filesystem: activeFilesystem || null })
                              .then(() => setStatusText(`Opened ${shownName(entry.name)} (read-only preview)`))
                              .catch((e) => setStatusText(String(e)));
                          }
                        }}
                      >
                        <td className="col-name">
                          <span className="entry-icon"><Icon name={entry.is_dir ? "folder" : fileIcon(entry.name)} /></span>
                          {shownName(entry.name)}
                          {isDamaged(entry) && (
                            <span className="entry-damaged" title={tr("Located in unreadable/missing sectors — may be incomplete or corrupt when extracted")}>
                              <svg viewBox="0 0 16 16" width="14" height="14" aria-hidden="true">
                                <path d="M2.5 2.5 L13.5 13.5 M13.5 2.5 L2.5 13.5" stroke="#ff3b30" strokeWidth="2.5" strokeLinecap="round" fill="none" />
                              </svg>
                            </span>
                          )}
                          {entry.deleted && (
                            <span className="entry-deleted" title={tr("Deleted entry — directory record remains; contents recovered on a best-effort basis")}>
                              <svg viewBox="0 0 16 16" width="14" height="14" aria-hidden="true">
                                <path d="M2.5 4 H13.5 M6 4 V2.5 h4 V4 M4 4 l0.8 9.2 a1.2 1.2 0 0 0 1.2 1.1 h4 a1.2 1.2 0 0 0 1.2-1.1 L12 4 M6.4 6.5 v5.5 M9.6 6.5 v5.5" stroke="#9a9aa0" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round" fill="none" />
                              </svg>
                            </span>
                          )}
                        </td>
                        {/* A zero-byte file's extent is never read, and mastering
                            tools leave filler there — the number is noise. */}
                        <td className="col-size">{entry.is_dir ? "—" : entry.size_bytes.toLocaleString()}</td>
                        <td className="col-lba">{(entry.is_dir && entry.lba === 0) || (!entry.is_dir && entry.size_bytes === 0) ? "—" : entry.lba}</td>
                        <td className="col-modified">{entry.modified}</td>
                        <td className="col-save">
                          <button className="btn-save" title={entry.is_dir ? tr("Save folder") : tr("Save file")} onClick={() => saveEntryAsking(entry)}><Icon name="download" /></button>
                          {showSelect && <input
                            type="checkbox"
                            className="row-check"
                            checked={selected.has(entry.name)}
                            onChange={() => setSelected((prev) => {
                              const s = new Set(prev);
                              if (s.has(entry.name)) s.delete(entry.name); else s.add(entry.name);
                              return s;
                            })}
                            onDoubleClick={(e) => e.stopPropagation()}
                          />}
                        </td>
                      </tr>
                    ))
                }
              </tbody>
            </table>
          )}

          {imagePath && viewMode === "filesystem" && entries.length === 0 && !error && (
            <div className="empty-dir">{tr("Empty folder")}</div>
          )}
        </div>
        </div>
      </div>

      {audioUrl && (
        <div className="audio-player">
          <span className="audio-player-label"><Icon name="music" /> {playingTrack !== null ? tr("Track {0}", String(playingTrack).padStart(2, "0")) : tr("Track")}</span>
          {/* Transport is ours rather than the browser's: the native audio controls
              differ per platform and offer 15-second seek and playback-rate buttons,
              neither of which suits a disc of songs. The element itself stays, hidden,
              as the actual decoder. Keyed on the URL so switching tracks builds a
              fresh element: assigning a new src to a playing <audio> doesn't reliably
              reload in WebKit. */}
          <audio
            key={audioUrl}
            ref={(el) => { audioElRef.current = el; if (el) el.volume = audioVolume; }}
            className="audio-player-el" src={audioUrl} autoPlay
            onEnded={() => { setIsPlaying(false); playNextTrack(); }}
            onPlay={() => setIsPlaying(true)}
            onPause={() => setIsPlaying(false)}
            onTimeUpdate={(e) => setAudioPos(e.currentTarget.currentTime)}
            onLoadedMetadata={(e) => { setAudioDur(e.currentTarget.duration || 0); setAudioPos(0); }}
          />
          <span className="audio-player-transport">
            <button
              className="audio-player-btn" title={tr("Previous track")} onClick={skipBack}
            >⏮</button>
            <button
              className="audio-player-btn audio-player-btn--play"
              title={isPlaying ? tr("Pause") : tr("Play")} onClick={togglePlay}
            ><Icon name={isPlaying ? "pause" : "play"} /></button>
            <button
              className="audio-player-btn" title={tr("Next track")}
              disabled={!adjacentTrack(1)} onClick={() => stepTrack(1)}
            >⏭</button>
          </span>
          <input
            className="audio-player-seek" type="range" min={0} max={audioDur || 0} step={0.01}
            value={Math.min(audioPos, audioDur || 0)}
            onChange={(e) => {
              const t = Number(e.target.value);
              setAudioPos(t);
              if (audioElRef.current) audioElRef.current.currentTime = t;
            }}
          />
          <span className="audio-player-time">{fmtTime(audioPos)} / {fmtTime(audioDur)}</span>
          <span className="audio-player-volume" title={tr("Volume {0}%", Math.round(audioVolume * 100))}>
            <span className="audio-player-volume-icon"><Icon name={audioVolume === 0 ? "muted" : "volume"} /></span>
            <input
              type="range" min={0} max={1} step={0.01} value={audioVolume}
              onChange={(e) => setAudioVolume(Number(e.target.value))}
            />
          </span>
          <button
            className={`audio-player-toggle${autoAdvance ? " audio-player-toggle--on" : ""}`}
            title={autoAdvance ? tr("Continuous play is on — the next track follows automatically") : tr("Continuous play is off — playback stops at the end of this track")}
            onClick={() => setAutoAdvance((v) => !v)}
          ><Icon name="repeat" /></button>
          <button className="audio-player-close" title={tr("Close player")} onClick={closePlayer}>✕</button>
        </div>
      )}

      </div>
      <div className="statusbar">
        {dump.running && <progress className="dump-status-progress" max={100}
          value={dump.starting ? undefined : dump.job?.progress.percentage ?? undefined}
          aria-label={dump.starting ? tr("Starting dump") : tr("{0} progress", dump.job?.stage || "Dump")}
          title={tr("Progress of the current dump stage")} /> }
        <span className="statusbar-left">{workspaceMode === "dump" ? "" : localizeMessage(statusText)}</span>
        <span className="statusbar-brand">whatever industries</span>
        <span className="statusbar-right">
          <span className="statusbar-version" title={tr("Release notes")} onClick={() => openUrl("https://github.com/whatever-industries/disc-xplorer/releases")}>{appVersion ? `v${appVersion}` : ""}</span>
        </span>
      </div>
    </div>
  );
}

export default App;
