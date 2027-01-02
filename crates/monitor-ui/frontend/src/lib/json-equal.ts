/**
 * Value equality for parsed JSON payloads, independent of object key order.
 * Polled state setters use it to keep the current reference, so a response that
 * says nothing new does not re-render the whole console.
 */
export const jsonEqual = (left: unknown, right: unknown): boolean => {
  if (Object.is(left, right)) return true;
  if (typeof left !== "object" || typeof right !== "object" || !left || !right) return false;
  if (Array.isArray(left) !== Array.isArray(right)) return false;
  const leftEntries = Object.entries(left);
  return (
    leftEntries.length === Object.keys(right).length &&
    leftEntries.every(
      ([key, value]) =>
        Object.hasOwn(right, key) && jsonEqual(value, (right as Record<string, unknown>)[key]),
    )
  );
};
