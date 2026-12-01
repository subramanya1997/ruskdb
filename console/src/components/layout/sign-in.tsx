"use client";

import { type FormEvent, useState } from "react";

import { Field } from "@/components/shared/field";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { keyStore } from "@/lib/auth/key-store";

/** Shown when the node requires a key and none (or a rejected one) is set. */
export function SignIn({ rejected }: { rejected: boolean }) {
  const [value, setValue] = useState("");
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (value.trim()) keyStore.set(value);
  };
  return (
    <div className="mx-auto mt-16 w-full max-w-md px-4">
      <Card>
        <CardHeader>
          <CardTitle>Sign in to this node</CardTitle>
          <CardDescription>
            {rejected
              ? "That key was not accepted. Check it and try again."
              : "This node requires an API key. Use the admin key or one created on the API keys page."}
          </CardDescription>
        </CardHeader>
        <CardContent>
          <form onSubmit={submit} className="grid gap-4">
            <Field label="API key" htmlFor="api-key" hint="Kept in this browser and sent only to this node.">
              <Input
                id="api-key"
                type="password"
                autoComplete="off"
                autoFocus
                value={value}
                onChange={(event) => setValue(event.target.value)}
                placeholder="rk_..."
              />
            </Field>
            <Button type="submit" disabled={!value.trim()}>
              Sign in
            </Button>
          </form>
        </CardContent>
      </Card>
    </div>
  );
}
