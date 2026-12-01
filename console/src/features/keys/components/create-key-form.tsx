"use client";

import { Check, Copy } from "lucide-react";
import { type FormEvent, useState } from "react";

import { Field } from "@/components/shared/field";
import { NativeSelect } from "@/components/shared/native-select";
import { ErrorNote } from "@/components/shared/states";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import type { KeyRole } from "@/lib/api/types";

import { useCreateKey } from "../hooks/use-keys";
import { ROLES } from "../roles";

export function CreateKeyForm() {
  const [name, setName] = useState("");
  const [role, setRole] = useState<KeyRole>("read");
  const [copied, setCopied] = useState(false);
  const create = useCreateKey();

  const submit = (event: FormEvent) => {
    event.preventDefault();
    setCopied(false);
    create.mutate({ name, role }, { onSuccess: () => setName("") });
  };
  const copy = async () => {
    if (!create.data) return;
    await navigator.clipboard.writeText(create.data.key);
    setCopied(true);
  };

  return (
    <Card>
      <CardHeader>
        <CardTitle>Create a key</CardTitle>
      </CardHeader>
      <CardContent className="grid min-w-0 grid-cols-[minmax(0,1fr)] gap-4">
        <form onSubmit={submit} className="grid gap-4 sm:grid-cols-[minmax(0,1fr)_12rem_auto] sm:items-start">
          <Field label="Name" htmlFor="key-name" hint="Where it will be used, so you can recognise it later.">
            <Input id="key-name" value={name} onChange={(e) => setName(e.target.value)} placeholder="Storefront search" required />
          </Field>
          <Field label="Role" htmlFor="key-role" hint={ROLES.find((r) => r.value === role)?.can}>
            <NativeSelect id="key-role" value={role} onChange={(e) => setRole(e.target.value as KeyRole)}>
              {ROLES.map((option) => (
                <option key={option.value} value={option.value}>
                  {option.label}
                </option>
              ))}
            </NativeSelect>
          </Field>
          <Button type="submit" className="sm:mt-[1.4rem]" disabled={create.isPending || !name.trim()}>
            {create.isPending ? "Creating" : "Create key"}
          </Button>
        </form>
        {create.error ? <ErrorNote error={create.error} /> : null}
        {create.data ? (
          <div className="min-w-0 rounded-lg border border-primary/40 bg-primary/5 p-3" role="status">
            <p className="text-sm font-medium">Copy this key now. It is not stored and cannot be shown again.</p>
            <div className="mt-2 flex items-center gap-2">
              <code className="min-w-0 flex-1 overflow-x-auto rounded bg-muted px-2 py-1.5 font-mono text-xs">{create.data.key}</code>
              <Button variant="outline" size="sm" className="shrink-0" onClick={copy}>
                {copied ? <Check aria-hidden /> : <Copy aria-hidden />}
                {copied ? "Copied" : "Copy"}
              </Button>
            </div>
          </div>
        ) : null}
      </CardContent>
    </Card>
  );
}
