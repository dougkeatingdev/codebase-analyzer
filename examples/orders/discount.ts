/** Apply a promotional discount and round to whole cents. */
export function applyDiscount(cents: number, percent: number) {
  return Math.round(cents * (100 - percent) / 100);
}
