import type { FieldType } from "@/lib/api/types";

export const FIELD_TYPES: { value: FieldType; label: string; hint: string }[] = [
  { value: "text", label: "Text", hint: "Full-text search, suggestions" },
  { value: "keyword", label: "Keyword", hint: "Exact values, filters, facets" },
  { value: "long", label: "Whole number", hint: "Ranges, sorting" },
  { value: "double", label: "Decimal", hint: "Ranges, sorting" },
  { value: "boolean", label: "True / false", hint: "Filters" },
  { value: "date", label: "Date", hint: "Ranges, sorting, time pruning" },
];

export const fieldTypeLabel = (type: FieldType) => FIELD_TYPES.find((t) => t.value === type)?.label ?? type;
