const CONTROLS = ("NUL SOH STX ETX EOT ENQ ACK BEL BS HT LF VT FF CR SO SI "
  + "DLE DC1 DC2 DC3 DC4 NAK SYN ETB CAN EM SUB ESC FS GS RS US").split(" ");

// A name from the disc as it should be displayed. Control characters draw as
// nothing, so a file named with only a line break looks nameless; each is
// spelled out instead (<LF> for a line break). Paths sent to the backend and
// copied names keep the real characters.
export function shownName(name: string): string {
  return name.replace(/[\x00-\x1f\x7f]/g, (c) => `<${CONTROLS[c.charCodeAt(0)] ?? "DEL"}>`);
}
