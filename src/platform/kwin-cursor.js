// Caricato da Ponte in KWin: comunica quando il cursore è sul bordo del
// desktop. Lontano dai bordi tace, così il mouse non genera traffico D-Bus.
const DESTINATION = "@DESTINATION@";
let wasAtEdge = false;

function report(force) {
    const p = workspace.cursorPos;
    const g = workspace.virtualScreenGeometry;
    const [x, y, gx, gy, gw, gh] =
        [p.x, p.y, g.x, g.y, g.width, g.height].map(Math.round);
    const atEdge = x <= gx || y <= gy || x >= gx + gw - 1 || y >= gy + gh - 1;
    if (force || atEdge || wasAtEdge) {
        // Testo unico: KWin non garantisce il tipo D-Bus dei numeri JavaScript.
        callDBus(DESTINATION, "/it/ponte/Cursor", "it.ponte.Cursor", "Report",
            [x, y, gx, gy, gw, gh].join(" "));
    }
    wasAtEdge = atEdge;
}

workspace.cursorPosChanged.connect(() => report(false));
workspace.virtualScreenGeometryChanged.connect(() => report(true));
report(true);
