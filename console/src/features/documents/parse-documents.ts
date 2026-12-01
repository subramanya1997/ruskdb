export interface ParsedDocuments {
  /** One compact JSON document per entry. */
  lines: string[];
  error?: string;
}

/**
 * Accepts either one JSON object per line or a single JSON array of objects,
 * and reports the first problem with its line number.
 */
export function parseDocuments(input: string): ParsedDocuments {
  const trimmed = input.trim();
  if (!trimmed) return { lines: [], error: "Paste at least one document." };

  if (trimmed.startsWith("[")) {
    try {
      const array: unknown = JSON.parse(trimmed);
      if (!Array.isArray(array) || array.some((doc) => !isObject(doc))) {
        return { lines: [], error: "The array must contain only JSON objects." };
      }
      return { lines: array.map((doc) => JSON.stringify(doc)) };
    } catch (cause) {
      return { lines: [], error: `Not valid JSON: ${(cause as Error).message}` };
    }
  }

  const lines: string[] = [];
  const rows = trimmed.split("\n");
  for (let i = 0; i < rows.length; i += 1) {
    const row = rows[i].trim();
    if (!row) continue;
    try {
      const doc: unknown = JSON.parse(row);
      if (!isObject(doc)) return { lines: [], error: `Line ${i + 1} is not a JSON object.` };
      lines.push(JSON.stringify(doc));
    } catch {
      return { lines: [], error: `Line ${i + 1} is not valid JSON. Put each document on one line, or paste a JSON array.` };
    }
  }
  return { lines };
}

const isObject = (value: unknown) => typeof value === "object" && value !== null && !Array.isArray(value);
