"use client";

import { NativeSelect } from "@/components/shared/native-select";

import { useIndexes } from "../hooks/use-indexes";

interface IndexPickerProps {
  id: string;
  value: string;
  onChange: (name: string) => void;
}

/** Chooses one of the node's indexes. Used by search and document entry. */
export function IndexPicker({ id, value, onChange }: IndexPickerProps) {
  const { data } = useIndexes();
  const names = data?.map((row) => row.index) ?? [];
  return (
    <NativeSelect id={id} value={value} onChange={(event) => onChange(event.target.value)} disabled={names.length === 0}>
      {names.length === 0 ? <option value="">No indexes</option> : null}
      {value && !names.includes(value) ? <option value={value}>{value}</option> : null}
      {names.map((name) => (
        <option key={name} value={name}>
          {name}
        </option>
      ))}
    </NativeSelect>
  );
}
