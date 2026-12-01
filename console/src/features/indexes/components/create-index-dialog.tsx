"use client";

import { Plus, Trash2 } from "lucide-react";
import { type FormEvent, useState } from "react";
import { toast } from "sonner";

import { Field } from "@/components/shared/field";
import { NativeSelect } from "@/components/shared/native-select";
import { ErrorNote } from "@/components/shared/states";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import type { FieldType, Properties } from "@/lib/api/types";

import { FIELD_TYPES } from "../field-types";
import { useCreateIndex } from "../hooks/use-indexes";

interface DraftField {
  id: number;
  name: string;
  type: FieldType;
}

const STARTER: DraftField[] = [
  { id: 1, name: "title", type: "text" },
  { id: 2, name: "category", type: "keyword" },
];

export function CreateIndexDialog() {
  const [open, setOpen] = useState(false);
  const [name, setName] = useState("");
  const [fields, setFields] = useState<DraftField[]>(STARTER);
  const [timestampField, setTimestampField] = useState("");
  const create = useCreateIndex();

  const dateFields = fields.filter((f) => f.type === "date" && f.name.trim());
  const update = (id: number, patch: Partial<DraftField>) =>
    setFields((all) => all.map((f) => (f.id === id ? { ...f, ...patch } : f)));

  const submit = (event: FormEvent) => {
    event.preventDefault();
    const properties: Properties = {};
    for (const field of fields) {
      if (field.name.trim()) properties[field.name.trim()] = { type: field.type };
    }
    const timestamp = dateFields.some((f) => f.name.trim() === timestampField) ? timestampField : undefined;
    create.mutate(
      { name: name.trim(), properties, timestampField: timestamp },
      {
        onSuccess: () => {
          toast.success(`Index ${name.trim()} created`);
          setOpen(false);
          setName("");
          setFields(STARTER);
          setTimestampField("");
        },
      },
    );
  };

  return (
    <>
      <Button onClick={() => setOpen(true)}>
        <Plus aria-hidden /> Create index
      </Button>
      <Dialog open={open} onOpenChange={setOpen}>
        <DialogContent className="sm:max-w-xl">
          <DialogHeader>
            <DialogTitle>Create an index</DialogTitle>
            <DialogDescription>Fields cannot be changed after creation, so list every field you will search or filter on.</DialogDescription>
          </DialogHeader>
          <form onSubmit={submit} className="grid gap-4">
            <Field label="Name" htmlFor="index-name" hint="Lowercase letters, digits, hyphens, underscores and dots.">
              <Input id="index-name" value={name} onChange={(e) => setName(e.target.value)} placeholder="products" spellCheck={false} required />
            </Field>
            <fieldset className="grid gap-2">
              <legend className="mb-1.5 text-sm font-medium">Fields</legend>
              {fields.map((field, position) => (
                <div key={field.id} className="flex gap-2">
                  <Input
                    aria-label={`Field ${position + 1} name`}
                    value={field.name}
                    onChange={(e) => update(field.id, { name: e.target.value })}
                    placeholder="field name"
                    spellCheck={false}
                  />
                  <NativeSelect
                    aria-label={`Field ${position + 1} type`}
                    className="w-40 shrink-0"
                    value={field.type}
                    onChange={(e) => update(field.id, { type: e.target.value as FieldType })}
                  >
                    {FIELD_TYPES.map((type) => (
                      <option key={type.value} value={type.value}>
                        {type.label}
                      </option>
                    ))}
                  </NativeSelect>
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    aria-label={`Remove field ${field.name || position + 1}`}
                    onClick={() => setFields((all) => all.filter((f) => f.id !== field.id))}
                  >
                    <Trash2 aria-hidden />
                  </Button>
                </div>
              ))}
              <Button
                type="button"
                variant="outline"
                size="sm"
                className="justify-self-start"
                onClick={() => setFields((all) => [...all, { id: Date.now(), name: "", type: "text" }])}
              >
                <Plus aria-hidden /> Add field
              </Button>
            </fieldset>
            {dateFields.length > 0 ? (
              <Field
                label="Timestamp field"
                htmlFor="timestamp-field"
                hint="Lets time-range queries skip data outside the range. Best for logs and events."
              >
                <NativeSelect id="timestamp-field" value={timestampField} onChange={(e) => setTimestampField(e.target.value)}>
                  <option value="">None</option>
                  {dateFields.map((field) => (
                    <option key={field.id} value={field.name.trim()}>
                      {field.name.trim()}
                    </option>
                  ))}
                </NativeSelect>
              </Field>
            ) : null}
            {create.error ? <ErrorNote error={create.error} /> : null}
            <DialogFooter>
              <Button type="button" variant="outline" onClick={() => setOpen(false)}>
                Cancel
              </Button>
              <Button type="submit" disabled={create.isPending || !name.trim()}>
                {create.isPending ? "Creating" : "Create index"}
              </Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
    </>
  );
}
