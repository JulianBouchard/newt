export type Point = readonly [x: number, y: number];

const round = (value: number) => Math.round(value * 10) / 10;

export function limb([x1, y1]: Point, [x2, y2]: Point, startRadius: number, endRadius: number): string {
  const length = Math.hypot(x2 - x1, y2 - y1);
  const [nx, ny] = [(y1 - y2) / length, (x2 - x1) / length];
  const at = (x: number, y: number, radius: number) => `${round(x + nx * radius)} ${round(y + ny * radius)}`;
  return `M${at(x1, y1, startRadius)}L${at(x2, y2, endRadius)}A${endRadius} ${endRadius} 0 0 0 ${at(x2, y2, -endRadius)}L${at(x1, y1, -startRadius)}`;
}

export function towards([x, y]: Point, degrees: number, distance: number): Point {
  const angle = (degrees * Math.PI) / 180;
  return [round(x + Math.cos(angle) * distance), round(y + Math.sin(angle) * distance)];
}

export function toe(ankle: Point, degrees: number, length: number): string {
  const at = (distance: number, side: number) => towards(towards(ankle, degrees, distance), degrees + 90, side).join(" ");
  return `M${at(4, -3.6)}Q${at(length * 0.6, -4.2)} ${at(length, -1)}Q${at(length + 2, 0)} ${at(length, 1)}Q${at(length * 0.6, 1.4)} ${at(4, 3.6)}`;
}

const HALF_WIDTHS: Point[] = [[300, 44], [340, 51], [380, 60], [430, 67], [490, 67], [540, 62], [592, 49], [644, 34]];

export function halfWidth(station: number): number {
  const next = HALF_WIDTHS.findIndex(([x]) => x >= station);
  if (next <= 0) return HALF_WIDTHS[0][1];
  const [[x1, w1], [x2, w2]] = [HALF_WIDTHS[next - 1], HALF_WIDTHS[next]];
  return round(w1 + ((w2 - w1) * (station - x1)) / (x2 - x1));
}

export function frame(station: number, inset = 0): string {
  const width = halfWidth(station) - inset;
  return `M${station} ${-width}Q${station + 12} 0 ${station} ${width}`;
}
