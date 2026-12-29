const number = "[+-]?(?:\\d+(?:\\.\\d*)?|\\.\\d+)(?:[eE][+-]?\\d+)?";
const pointPageRecord = new RegExp(
  `^ {4}Page (\\d+): width: (${number}) {2}height: (${number})$`,
);
const pointBoxRecord = new RegExp(
  `^ {6}x: (${number}) {2}y: (${number}) {2}width: (${number}) {2}height: (${number})$`,
);

// Historical replay hashes include the displayed geometry. Keep known formats
// intact, but never require boxes to derive or validate page rankings.
export function parseBoxes(lines, pages) {
  const [heading, ...records] = lines;
  if (heading === "Boxes: [x0, y0, x1, y1]; top-left; normalized 0..1") {
    const boxes = [];
    for (const line of records) {
      const match =
        /^ {4}page: (\d+) {2}block: (\d+) {2}box: (\[[^\]]+\])$/.exec(line);
      if (!match || !pages.includes(Number(match[1]))) return;
      let box;
      try {
        box = JSON.parse(match[3]);
      } catch {
        return;
      }
      if (
        box.length !== 4 ||
        !box.every((n) => Number.isFinite(n) && n >= 0 && n <= 1) ||
        box[0] >= box[2] ||
        box[1] >= box[3]
      )
        return;
      boxes.push({ page: Number(match[1]), block: Number(match[2]), box });
    }
    return { boxes };
  }
  if (heading !== "Boxes:") return;
  const point_boxes = [];
  const seen = new Set();
  let dimensions;
  for (const line of records) {
    const group = pointPageRecord.exec(line);
    if (group) {
      const [page, page_width, page_height] = group.slice(1).map(Number);
      if (
        !pages.includes(page) ||
        seen.has(page) ||
        ![page_width, page_height].every((n) => Number.isFinite(n) && n > 0)
      )
        return;
      seen.add(page);
      dimensions = { page, page_width, page_height };
      continue;
    }
    const rect = pointBoxRecord.exec(line);
    if (!rect || !dimensions) return;
    const [x, y, width, height] = rect.slice(1).map(Number);
    if (
      ![x, y, width, height].every(Number.isFinite) ||
      width < 0 ||
      height < 0
    )
      return;
    point_boxes.push({ ...dimensions, bbox: { x, y, width, height } });
  }
  if (
    point_boxes.length &&
    new Set(point_boxes.map((b) => b.page)).size === seen.size
  )
    return { point_boxes };
}
