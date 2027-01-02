import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it } from "vitest";
import { App } from "../App";
import { formatPrice, isMultipleOf } from "../services/format";
import { createDefaultIpcClient, type IpcClient, type ModifyReservationWire } from "../services/ipcClient";
import {
  describeOrderState,
  EXIT_CODES,
  IPC_SCHEMA_VERSION,
  isModifiable,
  type IpcCommand,
  type IpcResponse,
  type OrderWireRow,
  type SettleModifyReply,
} from "../types/ipc";

const SCOPE = { account_id: "PAPER-DEFAULT", mode: "Paper" } as const;

const RESTING: OrderWireRow = {
  internal_id: "00000000-0000-0000-0000-00000000000a",
  exchange: "NSE",
  tradingsymbol: "INFY",
  side: "Buy",
  product: "CNC",
  order_type: "Limit",
  validity: "Day",
  quantity: 10,
  filled_quantity: 0,
  price: "1480.00",
  trigger_price: null,
  state: "Acknowledged",
  version: 3,
  broker_sub_status: "OPEN",
  in_flight: { pending_cancel: false, pending_replace: null },
};

function previewOf(current: OrderWireRow, command: IpcCommand & { op: "order_modify" }) {
  return {
    current,
    proposed: {
      quantity: command.new_quantity ?? current.quantity,
      price: command.new_price ?? current.price,
      trigger_price: command.new_trigger_price ?? current.trigger_price,
    },
  };
}

type Modify = IpcCommand & { op: "order_modify" };
type Answer<C> = (command: C) => Partial<IpcResponse> | undefined | Promise<Partial<IpcResponse>>;

/** The native app's records. Give one to several clients to make them windows of the same app. */
class NativeRecords {
  held: ModifyReservationWire[] = [];
  readError: string | null = null;

  async list() {
    if (this.readError) throw new Error(this.readError);
    return this.held.map((record) => ({ ...record }));
  }
}

const refusal = (code: string, exit_code: number, message = code): Partial<IpcResponse> => ({
  ok: false,
  exit_code,
  error: { code, message, exit_code },
});

/** The preview backend with its orders replaced and the native app's reservations, recording every modify sent. */
function clientWith(
  orders: OrderWireRow[],
  answerModify?: Answer<Modify>,
  { native = new NativeRecords(), answerSettle }: { native?: NativeRecords; answerSettle?: Answer<IpcCommand> } = {},
): { client: IpcClient; modifies: Modify[]; native: NativeRecords } {
  const preview = createDefaultIpcClient();
  const modifies: Modify[] = [];
  const forget = (record: ModifyReservationWire) => {
    native.held = native.held.filter((r) => r !== record);
  };
  const client: IpcClient = {
    ...preview,
    listModifyReservations: () => native.list(),
    async call<T>(command: IpcCommand) {
      const reply = (fields: Partial<IpcResponse>) =>
        ({ schema_version: IPC_SCHEMA_VERSION, id: "t", ok: true, exit_code: 0, ...fields }) as IpcResponse<T>;
      if (command.op === "order_list") return reply({ data: { orders } });
      if (command.op === "order_settle_modify") {
        const record = native.held.find((r) => r.internal_id === command.internal_id);
        if (!record) return reply(refusal("NO_UNRESOLVED_MODIFY", 2));
        const answer = reply((await answerSettle?.(command)) ?? refusal("RECONCILE_FAILED", 6, "broker down"));
        if (answer.ok && (answer.data as unknown as SettleModifyReply).settled) forget(record);
        return answer;
      }
      if (command.op !== "order_modify") return preview.call<T>(command);
      if (!command.confirm) {
        modifies.push(command);
        const order = orders.find((o) => o.internal_id === command.internal_id)!;
        return reply((await answerModify?.(command)) ?? { data: previewOf(order, command) });
      }
      if (native.held.some((r) => r.internal_id === command.internal_id)) {
        return reply(refusal("MODIFY_UNRESOLVED", 3, "another change is unsettled"));
      }
      const record: ModifyReservationWire = {
        internal_id: command.internal_id,
        summary: `Price ${command.new_price}`,
        in_flight: true,
        sent_version: command.expected_version,
      };
      native.held = [...native.held, record];
      modifies.push(command);
      const answer = (await answerModify?.(command)) ?? { data: { status: "replace_accepted", ledger_error: null } };
      if (answer.exit_code === EXIT_CODES.UNKNOWN_ORDER) record.in_flight = false;
      else forget(record);
      return reply(answer);
    },
  };
  return { client, modifies, native };
}

async function openModifyForm() {
  fireEvent.click(await screen.findByRole("button", { name: "Modify INFY order" }));
  return within(screen.getByRole("region", { name: "Modify order" }));
}

describe("order states in words", () => {
  it.each([
    ["Cancelled", { state: "NotFilled", broker_sub_status: "Cancelled" }],
    ["Rejected", { state: "NotFilled", broker_sub_status: "Rejected" }],
    ["Not filled", { state: "NotFilled", broker_sub_status: null }],
    ["Part filled, rest cancelled", { state: "PartiallyCancelled" }],
    ["Open", { state: "Acknowledged" }],
    ["Unknown (Escalated)", { state: { Unknown: { escalated: true } } }],
  ] as Array<[string, Partial<OrderWireRow>]>)("says %s", (label, fields) => {
    expect(describeOrderState({ ...RESTING, ...fields })).toBe(label);
  });

  it("offers a modify only for a resting order with no change pending", () => {
    expect(isModifiable(RESTING)).toBe(true);
    expect(isModifiable({ ...RESTING, state: "Filled" })).toBe(false);
    expect(isModifiable({ ...RESTING, state: { Unknown: { escalated: false } } })).toBe(false);
    expect(isModifiable({ ...RESTING, in_flight: { pending_cancel: true, pending_replace: null } })).toBe(false);
    expect(isModifiable({ ...RESTING, in_flight: { pending_cancel: false, pending_replace: {} } })).toBe(false);
  });
});

describe("the orders tab", () => {
  beforeEach(() => localStorage.clear());

  it("shows a cancelled order as cancelled, with the reason", async () => {
    const ended = { ...RESTING, state: "NotFilled", broker_sub_status: "Cancelled", reject_reason_plain: "Cancelled by user" };
    render(<App clientOverride={clientWith([ended as OrderWireRow]).client} />);
    expect(await screen.findByText("Cancelled")).toBeInTheDocument();
    expect(screen.getByText("Cancelled by user")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Modify INFY order" })).toBeNull();
  });

  it("previews a modify, then sends only the previewed change", async () => {
    const { client, modifies } = clientWith([RESTING]);
    render(<App clientOverride={client} />);
    const form = await openModifyForm();
    const confirm = form.getByRole("button", { name: "Confirm change" });
    expect(confirm).toBeDisabled();

    fireEvent.change(form.getByLabelText("New price"), { target: { value: "1470.00" } });
    fireEvent.click(form.getByRole("button", { name: "Preview change" }));
    expect(await form.findByText("Price ₹1,480.00 → ₹1,470.00")).toBeInTheDocument();
    expect(confirm).toBeEnabled();

    fireEvent.change(form.getByLabelText("New quantity"), { target: { value: "5" } });
    expect(confirm).toBeDisabled();
    fireEvent.click(form.getByRole("button", { name: "Preview change" }));
    await waitFor(() => expect(confirm).toBeEnabled());
    fireEvent.click(confirm);

    expect(await screen.findByText("Modified NSE:INFY")).toBeInTheDocument();
    expect(modifies.map((m) => m.confirm)).toEqual([false, false, true]);
    expect(modifies[2]).toMatchObject({
      internal_id: RESTING.internal_id,
      new_quantity: 5,
      new_price: "1470.00",
      new_trigger_price: null,
      new_order_type: null,
      expected_version: 3,
    });
  });

  it("refuses an unchanged or already filled quantity without asking the service", async () => {
    const { client, modifies } = clientWith([{ ...RESTING, state: "PartiallyFilled", filled_quantity: 4 }]);
    render(<App clientOverride={client} />);
    const form = await openModifyForm();
    fireEvent.click(form.getByRole("button", { name: "Preview change" }));
    expect(form.getByText("Nothing has changed")).toBeInTheDocument();
    fireEvent.change(form.getByLabelText("New quantity"), { target: { value: "4" } });
    fireEvent.click(form.getByRole("button", { name: "Preview change" }));
    expect(form.getByText("Quantity must be more than the 4 already filled")).toBeInTheDocument();
    expect(modifies).toHaveLength(0);
  });

  const LOST: Partial<IpcResponse> = {
    ok: false,
    exit_code: EXIT_CODES.UNKNOWN_ORDER,
    error: { code: "UNKNOWN_ORDER_STATE", message: "connection closed", exit_code: 7 },
  };

  async function changePrice(form: Awaited<ReturnType<typeof openModifyForm>>, to: string) {
    fireEvent.change(form.getByLabelText("New price"), { target: { value: to } });
    fireEvent.click(form.getByRole("button", { name: "Preview change" }));
    await waitFor(() => expect(form.getByRole("button", { name: "Confirm change" })).toBeEnabled());
    fireEvent.click(form.getByRole("button", { name: "Confirm change" }));
  }

  it("sends a modify once when its reply is lost, however the form is reopened", async () => {
    const other = { ...RESTING, internal_id: "00000000-0000-0000-0000-00000000000b", tradingsymbol: "TCS" };
    const { client, modifies } = clientWith([RESTING, other], (command) => (command.confirm ? LOST : undefined));
    const view = render(<App clientOverride={client} />);
    const form = await openModifyForm();
    await changePrice(form, "1470.00");
    fireEvent.click(screen.getByRole("button", { name: "POSITIONS" }));
    expect(await form.findByText(/Do not send it again/)).toBeInTheDocument();

    const expectBlocked = (reopened: typeof form) => {
      expect(reopened.getByText(/Do not send it again/)).toHaveTextContent("Price 1470.00");
      expect(reopened.getByLabelText("New price")).toBeDisabled();
      expect(reopened.queryByRole("button", { name: "Confirm change" })).toBeNull();
    };
    fireEvent.click(form.getByRole("button", { name: "Close" }));
    fireEvent.click(screen.getByRole("button", { name: "ORDERS" }));
    expect(screen.getByText("Modify outcome unknown")).toBeInTheDocument();
    expectBlocked(await openModifyForm());

    fireEvent.click(screen.getByRole("button", { name: "Modify TCS order" }));
    expect(screen.queryByText(/Do not send it again/)).toBeNull();
    expectBlocked(await openModifyForm());

    view.unmount();
    render(<App clientOverride={client} />);
    expectBlocked(await openModifyForm());
    expect(modifies.filter((m) => m.confirm)).toHaveLength(1);
  });

  const readyToConfirm = async (form: Awaited<ReturnType<typeof openModifyForm>>, to: string) => {
    fireEvent.change(form.getByLabelText("New price"), { target: { value: to } });
    fireEvent.click(form.getByRole("button", { name: "Preview change" }));
    await waitFor(() => expect(form.getByRole("button", { name: "Confirm change" })).toBeEnabled());
  };

  it("sends nothing while the records of earlier changes cannot be read", async () => {
    const native = new NativeRecords();
    native.readError = "store is corrupt";
    const { client, modifies } = clientWith([RESTING], undefined, { native });
    render(<App clientOverride={client} />);
    const form = await openModifyForm();
    expect(await form.findByText(/none can be sent: store is corrupt/)).toBeInTheDocument();
    expect(form.getByRole("button", { name: "Preview change" })).toBeDisabled();
    expect(modifies).toHaveLength(0);
  });

  it("blocks a second window while the first is sending and after its reply is lost", async () => {
    const native = new NativeRecords();
    let loseReply = () => {};
    const lost = new Promise<Partial<IpcResponse>>((resolve) => {
      loseReply = () => resolve(LOST);
    });
    const first = clientWith([RESTING], (command) => (command.confirm ? lost : undefined), { native });
    const second = clientWith([RESTING], undefined, { native });
    const firstReply = first.client.call({
      op: "order_modify", ...SCOPE, internal_id: RESTING.internal_id, new_order_type: null, new_validity: null,
      new_quantity: null, new_price: "1475.00", new_trigger_price: null, new_market_protection: null,
      expected_version: 3, confirm: true, confirm_warnings: false, override_note: null,
    });

    render(<App clientOverride={second.client} />);
    const form = await openModifyForm();
    expect(await form.findByText(/is being sent \(Price 1475.00\)/)).toBeInTheDocument();
    expect(form.getByRole("button", { name: "Preview change" })).toBeDisabled();
    expect(form.queryByRole("button", { name: "Check outcome" })).toBeNull();

    loseReply();
    await firstReply;
    fireEvent.click(form.getByRole("button", { name: "Close" }));
    expect(await screen.findByText("Modify outcome unknown", {}, { timeout: 5000 })).toBeInTheDocument();
    expect(second.modifies).toHaveLength(0);
  }, 10_000);

  it("keeps the other window's unknown change when its own confirm is refused", async () => {
    const { client, modifies, native } = clientWith([RESTING]);
    render(<App clientOverride={client} />);
    const form = await openModifyForm();
    await readyToConfirm(form, "1470.00");
    const theirs = { internal_id: RESTING.internal_id, summary: "Price 1475.00", in_flight: false, sent_version: 3 };
    native.held = [theirs];
    fireEvent.click(form.getByRole("button", { name: "Confirm change" }));
    expect(await form.findByText(/Do not send it again/)).toHaveTextContent("Price 1475.00");
    expect(native.held).toEqual([theirs]);
    expect(modifies.filter((m) => m.confirm)).toHaveLength(0);
  });

  it.each([
    ["the broker cannot be asked", undefined, /broker down/],
    [
      "the broker did not list the order",
      { data: { settled: false, message: "The broker did not list this order.", order: RESTING } },
      /did not list this order/,
    ],
    [
      "the order is unchanged and the change may still apply",
      { data: { settled: false, message: "The broker does not show the change yet.", order: RESTING } },
      /does not show the change yet/,
    ],
  ])("keeps the block when %s", async (_, answer, explanation) => {
    const { client, native } = clientWith([RESTING], (command) => (command.confirm ? LOST : undefined), {
      answerSettle: () => answer as Partial<IpcResponse> | undefined,
    });
    render(<App clientOverride={client} />);
    const form = await openModifyForm();
    await changePrice(form, "1470.00");
    fireEvent.click(await form.findByRole("button", { name: "Check outcome" }));
    expect(await form.findByText(explanation)).toBeInTheDocument();
    expect(native.held).toHaveLength(1);
    fireEvent.click(form.getByRole("button", { name: "Close" }));
    expect((await openModifyForm()).getByText(/Do not send it again/)).toBeInTheDocument();
  });

  it("lifts the block when the service says the change is settled", async () => {
    const orders = [{ ...RESTING }];
    const applied = { ...RESTING, price: "1470.00", version: 5 };
    const { client } = clientWith(orders, (command) => (command.confirm ? LOST : undefined), {
      answerSettle: () => {
        orders[0] = applied;
        return { data: { settled: true, message: "The change is settled.", order: applied } };
      },
    });
    render(<App clientOverride={client} />);
    const form = await openModifyForm();
    await changePrice(form, "1470.00");
    fireEvent.click(await form.findByRole("button", { name: "Check outcome" }));
    expect(await screen.findByText("The change is settled. NSE:INFY: Qty 10, Price ₹1,470.00")).toBeInTheDocument();
    await waitFor(() => expect(screen.queryByText("Modify outcome unknown")).toBeNull());
    expect((await openModifyForm()).getByLabelText("New price")).toBeEnabled();
  });

  it("shows a change of one tick in a contract priced to four decimals", async () => {
    const usd = { ...RESTING, exchange: "CDS", tradingsymbol: "INFY", price: "83.1225" } as OrderWireRow;
    const { client } = clientWith([usd], (command) => (command.confirm ? LOST : undefined));
    render(<App clientOverride={client} />);
    expect(await screen.findByText("₹83.1225")).toBeInTheDocument();
    const form = await openModifyForm();
    await readyToConfirm(form, "83.1250");
    expect(form.getByText("Price ₹83.1225 → ₹83.125")).toBeInTheDocument();
    fireEvent.click(form.getByRole("button", { name: "Confirm change" }));
    expect(await form.findByText(/Do not send it again/)).toHaveTextContent("Price 83.1250");
  });

  it("previews the terms the service holds, not the ones last listed", async () => {
    const { client, modifies } = clientWith([RESTING], (command) =>
      command.confirm ? undefined : { data: { ...previewOf({ ...RESTING, price: "1490.00", version: 4 }, command) } },
    );
    render(<App clientOverride={client} />);
    const form = await openModifyForm();
    fireEvent.change(form.getByLabelText("New price"), { target: { value: "1470.00" } });
    fireEvent.click(form.getByRole("button", { name: "Preview change" }));
    expect(await form.findByText("Price ₹1,490.00 → ₹1,470.00")).toBeInTheDocument();
    fireEvent.click(form.getByRole("button", { name: "Confirm change" }));
    await waitFor(() => expect(modifies).toHaveLength(2));
    expect(modifies[1].expected_version).toBe(4);
  });

  it("withdraws a preview when the order changes after it", async () => {
    const orders = [{ ...RESTING }];
    render(<App clientOverride={clientWith(orders).client} />);
    const form = await openModifyForm();
    fireEvent.change(form.getByLabelText("New price"), { target: { value: "1470.00" } });
    fireEvent.click(form.getByRole("button", { name: "Preview change" }));
    await waitFor(() => expect(form.getByRole("button", { name: "Confirm change" })).toBeEnabled());
    orders[0] = { ...RESTING, state: "PartiallyFilled", filled_quantity: 2, version: 4 };
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    expect(await form.findByText("The order has changed since. Preview again.")).toBeInTheDocument();
    expect(form.getByRole("button", { name: "Confirm change" })).toBeDisabled();
  });

  it("warns when the broker accepted a modify that OM could not save", async () => {
    const { client } = clientWith([RESTING], (command) =>
      command.confirm ? { data: { status: "replace_accepted", ledger_error: "disk full" } } : undefined,
    );
    render(<App clientOverride={client} />);
    await changePrice(await openModifyForm(), "1470.00");
    expect(await screen.findByText(/could not save it: disk full. Reconcile/)).toHaveAttribute("role", "alert");
  });
});

describe("the browser preview backend", () => {
  const firstOrder = async (client: IpcClient) =>
    (await client.call<{ orders: OrderWireRow[] }>({ op: "order_list", ...SCOPE, open_only: false, limit: 10 })).data!.orders[0];

  it("cancels and modifies the orders it lists", async () => {
    const client = createDefaultIpcClient();
    const { internal_id } = await firstOrder(client);
    const change = {
      ...SCOPE, internal_id, new_order_type: null, new_validity: null, new_quantity: null, new_trigger_price: null,
      new_market_protection: null, expected_version: null, confirm: true, confirm_warnings: false, override_note: null,
    };
    const offTick = await client.call({ op: "order_modify", ...change, new_price: "3890.03" });
    expect(offTick.error?.code).toBe("PRICE_NOT_ON_TICK");
    await client.call({ op: "order_modify", ...change, new_price: "3890.00" });
    expect((await firstOrder(client)).price).toBe("3890.00");

    await client.call({ op: "order_cancel", ...SCOPE, internal_id, reason: "test", confirm: true });
    expect(describeOrderState(await firstOrder(client))).toBe("Part filled, rest cancelled");
    const again = await client.call({ op: "order_cancel", ...SCOPE, internal_id, reason: "test", confirm: true });
    expect(again.ok).toBe(false);
  });

  it("keeps the trigger price of a stop order", async () => {
    const client = createDefaultIpcClient();
    await client.call({
      op: "order_place", ...SCOPE, exchange: "NSE", tradingsymbol: "INFY", side: "Sell", product: "CNC",
      order_type: "StopLossLimit", validity: "Day", quantity: 1, price: "1490.00", trigger_price: "1495.00",
      planned_stop_price: null, market_protection: null, role: "Entry", request_id: null, confirm: true,
      confirm_warnings: false, override_note: null,
    });
    const placed = await firstOrder(client);
    expect(placed.trigger_price).toBe("1495.00");
    await client.call({
      op: "order_modify", ...SCOPE, internal_id: placed.internal_id, new_order_type: null, new_validity: null,
      new_quantity: null, new_price: null, new_trigger_price: "1494.00", new_market_protection: null,
      expected_version: placed.version!, confirm: true, confirm_warnings: false, override_note: null,
    });
    expect((await firstOrder(client)).trigger_price).toBe("1494.00");
  });

  it("refuses what it cannot do instead of reporting success", async () => {
    const reply = await createDefaultIpcClient().call({ op: "session_logout", ...SCOPE });
    expect(reply.ok).toBe(false);
    expect(reply.error?.code).toBe("PREVIEW_UNSUPPORTED");
  });

  it("does not claim to flatten the positions it still shows", async () => {
    const client = createDefaultIpcClient();
    const quantities = async () =>
      (await client.call<{ net: { quantity: number }[] }>({ op: "positions", ...SCOPE })).data!.net.map((p) => p.quantity);
    expect(await quantities()).toEqual([10]);
    for (const confirm of [false, true]) {
      const reply = await client.call({
        op: "risk_flatten", ...SCOPE, confirm, note: null, symbols: null, bounded_limit_prices: null,
      });
      expect(reply.error?.code).toBe("PREVIEW_UNSUPPORTED");
    }
    expect(await quantities()).toEqual([10]);
    const status = await client.call<{ is_halted: boolean }>({ op: "risk_status", ...SCOPE });
    expect(status.data?.is_halted).toBe(false);
  });
});

it("shows every significant digit of a price", () => {
  expect(formatPrice("83.1225")).toBe("₹83.1225");
  expect(formatPrice("83.1250")).toBe(formatPrice("83.125"));
  expect(formatPrice("1480")).toBe("₹1,480.00");
  expect(formatPrice("1480.5")).toBe("₹1,480.50");
  expect(formatPrice(null)).toBe("—");
});

it("checks tick sizes exactly", () => {
  expect(isMultipleOf("1480.05", "0.05")).toBe(true);
  expect(isMultipleOf("1480.03", "0.05")).toBe(false);
  expect(isMultipleOf("83.1225", "0.0025")).toBe(true);
  expect(isMultipleOf("1480.0500001", "0.05")).toBe(false);
  expect(isMultipleOf("1480.0500000", "0.05")).toBe(true);
  expect(isMultipleOf("1480", "0.05")).toBe(true);
  expect(isMultipleOf("1480.05", "0")).toBe(false);
});
