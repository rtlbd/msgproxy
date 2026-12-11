// Who may log in to the Console. Read-only: operators are made at the command line.

import { useQuery } from "@tanstack/react-query";
import { errorMessage } from "../../api/errors";
import { Notice, PageHeader, Spinner, Table, cx, formatDate, relativeTime, td, th } from "../../ui";
import { consoleApi } from "../api";

export function OperatorsPage() {
  const operators = useQuery({ queryKey: ["console", "operators"], queryFn: consoleApi.operators });
  return (
    <>
      <PageHeader title="Operators">
        People who may log in to the Console. Two-factor login is required of each. Operators are
        added and removed on the server: <code className="font-mono">msgproxy user operator grant EMAIL</code>,{" "}
        <code className="font-mono">revoke</code>.
      </PageHeader>
      {operators.isPending && <Spinner label="Loading operators" />}
      {operators.isError && <Notice tone="error">{errorMessage(operators.error)}</Notice>}
      {operators.data && (
        <Table caption="Operators">
          <thead>
            <tr>
              <th className={th}>Operator</th>
              <th className={th}>Since</th>
              <th className={th}>Two-factor login</th>
              <th className={th}>Last seen</th>
            </tr>
          </thead>
          <tbody>
            {operators.data.map((o) => (
              <tr key={o.id}>
                <td className={td}>
                  <span className="font-semibold">{o.name || o.email}</span>
                  {o.name && <span className="block text-sm text-moss">{o.email}</span>}
                  {o.disabled && <span className="block text-sm font-semibold text-brick">disabled</span>}
                </td>
                <td className={td}>{o.operator_since ? formatDate(o.operator_since) : "—"}</td>
                <td className={cx(td, o.two_factor_enabled ? "text-bottle" : "font-semibold text-brick")}>
                  {o.two_factor_enabled ? "on" : "off: cannot log in"}
                </td>
                <td className={cx(td, "text-moss")}>{relativeTime(o.last_seen_at)}</td>
              </tr>
            ))}
          </tbody>
        </Table>
      )}
    </>
  );
}
