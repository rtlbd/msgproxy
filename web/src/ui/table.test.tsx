import { render, screen, waitFor } from "@testing-library/react";
import { useState } from "react";
import { describe, expect, it } from "vitest";
import { Table, td, th } from "./index";

function Rows() {
  const [rows, setRows] = useState(["one"]);
  return (
    <>
      <button type="button" onClick={() => setRows([...rows, "two"])}>
        Add
      </button>
      <Table caption="Things">
        <thead>
          <tr>
            <th className={th}>Name</th>
            <th className={th}>Size</th>
            <th className={th}>
              <span className="sr-only">Actions</span>
            </th>
          </tr>
        </thead>
        <tbody>
          {rows.map((r) => (
            <tr key={r}>
              <td className={td}>{r}</td>
              <td className={td}>{r.length}</td>
              <td className={td}>
                <button type="button">Remove {r}</button>
              </td>
            </tr>
          ))}
          <tr>
            <td colSpan={3}>The end</td>
          </tr>
        </tbody>
      </Table>
    </>
  );
}

describe("Table on a phone", () => {
  it("labels each cell with its column, for the card layout", async () => {
    render(<Rows />);
    expect(screen.getByText("one").closest("td")?.dataset.label).toBe("Name");
    expect(screen.getByText("3").closest("td")?.dataset.label).toBe("Size");
    // A heading only screen readers read labels nothing: the actions take the card's width.
    expect(screen.getByRole("button", { name: "Remove one" }).closest("td")?.dataset.label).toBe("");
    // A cell across several columns has no single heading.
    expect(screen.getByText("The end").closest("td")?.dataset.label).toBe("");
    expect(screen.getByRole("table").className).toContain("stack-table");
  });

  it("labels rows that arrive later", async () => {
    render(<Rows />);
    screen.getByRole("button", { name: "Add" }).click();
    await waitFor(() => expect(screen.getByText("two").closest("td")?.dataset.label).toBe("Name"));
  });

  it("keeps the columns when asked not to stack", () => {
    render(
      <Table stack={false}>
        <thead>
          <tr>
            <th className={th}>Day</th>
          </tr>
        </thead>
        <tbody>
          <tr>
            <td className={td}>Monday</td>
          </tr>
        </tbody>
      </Table>,
    );
    expect(screen.getByRole("table").className).not.toContain("stack-table");
    expect(screen.getByText("Monday").closest("td")?.dataset.label).toBeUndefined();
  });
});

describe("Table's preview on a phone", () => {
  function Long() {
    return (
      <Table caption="Long" phoneRows={2}>
        <thead>
          <tr>
            <th className={th}>N</th>
          </tr>
        </thead>
        <tbody>
          {[1, 2, 3, 4, 5].map((n) => (
            <tr key={n}>
              <td className={td}>row {n}</td>
            </tr>
          ))}
        </tbody>
      </Table>
    );
  }

  it("folds the rows past phoneRows behind a button, and shows them on a press", async () => {
    render(<Long />);
    const row = (n: number) => screen.getByText(`row ${n}`).closest("tr")!;
    await waitFor(() => expect(row(3).hasAttribute("data-folded")).toBe(true));
    expect(row(2).hasAttribute("data-folded")).toBe(false);
    const more = screen.getByRole("button", { name: "Show 3 more" });
    more.click();
    await waitFor(() => expect(row(5).hasAttribute("data-folded")).toBe(false));
    expect(screen.queryByRole("button", { name: /more/ })).toBeNull();
  });
});
