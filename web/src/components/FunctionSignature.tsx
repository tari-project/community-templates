import type { FunctionDef, TypeDef } from "../api/client";

type FunctionKindV2 =
  | "Function"
  | { Method: "Ref" | "RefMut" }
  | { Migration: { from: unknown } };

type ExtendedFunctionDef = FunctionDef & {
  kind?: FunctionKindV2;
  is_migration?: boolean;
};

function formatWellKnownType(value: unknown): string {
  if (typeof value === "string") return value;
  if (value && typeof value === "object") {
    const entries = Object.entries(value as Record<string, unknown>);
    if (entries.length === 1) {
      const [variant, inner] = entries[0];
      if (inner == null) return variant;
      return `${variant}<${formatType(inner as TypeDef)}>`;
    }
  }
  return "?";
}

function formatType(t: TypeDef | unknown): string {
  if (typeof t === "string") return t;
  if (!t || typeof t !== "object") return "?";
  const obj = t as Record<string, unknown>;
  if ("Vec" in obj) return `Vec<${formatType(obj.Vec)}>`;
  if ("Option" in obj) return `Option<${formatType(obj.Option)}>`;
  if ("Tuple" in obj && Array.isArray(obj.Tuple)) {
    return `(${obj.Tuple.map(formatType).join(", ")})`;
  }
  if ("Other" in obj && obj.Other && typeof obj.Other === "object" && "name" in obj.Other) {
    return String((obj.Other as { name: unknown }).name);
  }
  if ("WellKnown" in obj) return formatWellKnownType(obj.WellKnown);
  return "?";
}

function isMigration(f: ExtendedFunctionDef): boolean {
  if (f.is_migration) return true;
  return Boolean(f.kind && typeof f.kind === "object" && "Migration" in f.kind);
}

function isMethod(f: ExtendedFunctionDef): boolean {
  if (f.kind) {
    return typeof f.kind === "object" && "Method" in f.kind;
  }
  return f.arguments.length > 0 && f.arguments[0].name === "self";
}

function isMutatingMethod(f: ExtendedFunctionDef): boolean {
  if (f.kind && typeof f.kind === "object" && "Method" in f.kind) {
    return f.kind.Method === "RefMut";
  }
  return Boolean(f.is_mut);
}

function isConstructor(f: ExtendedFunctionDef): boolean {
  // A non-method is only a constructor if it returns Self or Component<...>.
  // Anything else is a plain associated function.
  if (isMethod(f) || isMigration(f)) return false;
  const out = f.output as unknown;
  if (!out || typeof out !== "object") return false;
  const obj = out as Record<string, unknown>;
  if ("Other" in obj && obj.Other && typeof obj.Other === "object" && "name" in obj.Other) {
    const name = String((obj.Other as { name: unknown }).name);
    return name === "Self" || name.startsWith("Component<");
  }
  if ("WellKnown" in obj) {
    const wk = formatWellKnownType(obj.WellKnown);
    return wk === "ComponentAddress" || wk.startsWith("Component<");
  }
  return false;
}

export default function FunctionSignature({
  func,
  doc,
}: {
  func: FunctionDef;
  doc?: string;
}) {
  const extFunc = func as ExtendedFunctionDef;
  const isMig = isMigration(extFunc);
  const isCtor = isConstructor(extFunc);
  const isMeth = isMethod(extFunc);
  const isMut = isMutatingMethod(extFunc);
  const trimmedDoc = doc?.trim();
  const returnType = formatType(func.output);

  return (
    <div
      style={{
        padding: "0.75rem 1rem",
        background: "var(--grad-accent)",
        border: "1px solid var(--color-purple-dim)",
        borderRadius: "var(--radius)",
        marginBottom: "0.5rem",
        fontFamily: "var(--font-mono)",
        fontSize: "0.85rem",
      }}
    >
      <div style={{ display: "flex", alignItems: "center", gap: "0.5rem", flexWrap: "wrap" }}>
        {isCtor && <span className="badge badge--green">constructor</span>}
        {isMig && <span className="badge badge--purple">migration</span>}
        {isMeth && isMut && <span className="badge badge--purple">mut</span>}
        {isMeth && !isMut && <span className="badge badge--muted">read</span>}
        {!isCtor && !isMig && !isMeth && <span className="badge badge--muted">fn</span>}
        <span style={{ color: "var(--color-purple)", fontWeight: 600 }}>
          {func.name}
        </span>
        <span style={{ color: "var(--text-muted)" }}>(</span>
        {func.arguments
          .filter((a) => a.name !== "self")
          .map((arg, i, arr) => (
            <span key={`${arg.name}-${i}`}>
              <span style={{ color: "var(--color-ink)" }}>{arg.name}</span>
              <span style={{ color: "var(--text-muted)" }}>
                : {formatType(arg.arg_type)}
              </span>
              {i < arr.length - 1 && (
                <span style={{ color: "var(--text-muted)" }}>, </span>
              )}
            </span>
          ))}
        <span style={{ color: "var(--text-muted)" }}>)</span>
        {returnType !== "Unit" && (
          <span style={{ color: "var(--text-muted)" }}>
            {" → "}
            <span style={{ color: "var(--color-green)" }}>
              {returnType}
            </span>
          </span>
        )}
      </div>
      {trimmedDoc && (
        <pre
          style={{
            marginTop: "0.5rem",
            marginBottom: 0,
            padding: 0,
            background: "transparent",
            border: "none",
            color: "var(--text-muted)",
            fontFamily: "var(--font-mono)",
            fontSize: "0.8rem",
            whiteSpace: "pre-wrap",
            wordBreak: "break-word",
          }}
        >
          {trimmedDoc}
        </pre>
      )}
    </div>
  );
}
