import { screen, within } from "@testing-library/react";
import i18n from "i18next";
import { beforeAll, describe, expect, it, vi } from "vitest";
import { RequestDetailPanel } from "@/components/usage/RequestDetailPanel";
import { RequestLogTable } from "@/components/usage/RequestLogTable";
import zh from "@/i18n/locales/zh.json";
import type { RequestLog } from "@/types/usage";
import { renderWithQueryClient as render } from "../utils/testQueryClient";

const queries = vi.hoisted(() => ({
  useRequestLogs: vi.fn(),
  useRequestDetail: vi.fn(),
}));
vi.mock("@/lib/query/usage", () => queries);

const description = "请求选择了 Fast，成本按 2 倍估算";
const base = {
  requestId: "legacy",
  providerId: "provider",
  appType: "codex",
  model: "model-fast",
  requestModel: "model-alias",
  costMultiplier: "2",
  responseServiceTier: "fast",
  inputTokens: 400,
  freshInputTokens: 400,
  outputTokens: 2_000,
  cacheReadTokens: 0,
  cacheCreationTokens: 0,
  inputCostUsd: "0.001",
  outputCostUsd: "0.009",
  cacheReadCostUsd: "0",
  cacheCreationCostUsd: "0",
  totalCostUsd: "0.0200",
  isStreaming: true,
  latencyMs: 350,
  firstTokenMs: 100,
  statusCode: 200,
  createdAt: 1_759_212_000,
};
const fast = {
  ...base,
  requestId: "sidebar",
  requestedServiceTier: "fast",
  responseServiceTier: "default",
  providerName: "Codex (Sidebar)",
  dataSource: "codex_sidebar",
  costMultiplier: "1",
  latencyMs: 0,
  reasoningOutputTokens: 516,
};
const standard = {
  ...base,
  requestId: "standard",
  requestedServiceTier: "default",
};
const unknown: RequestLog[] = [
  base,
  { ...base, requestId: "null", requestedServiceTier: null },
  { ...base, requestId: "other", requestedServiceTier: "priority" },
  { ...base, requestId: "case", requestedServiceTier: "FAST" },
  {
    ...base,
    requestId: "non-codex",
    appType: "claude",
    requestedServiceTier: "fast",
  },
];

function showDetail(request: RequestLog) {
  queries.useRequestDetail.mockReturnValue({ data: request });
  render(
    <RequestDetailPanel requestId={request.requestId} onClose={vi.fn()} />,
  );
}

describe("Codex requested service tier", () => {
  beforeAll(() => {
    i18n.addResourceBundle("zh", "translation", zh);
  });

  it("marks only the explicit Fast request in its model cell without changing its cost", () => {
    const logs = [fast, standard, ...unknown];
    queries.useRequestLogs.mockReturnValue({
      data: { data: logs, total: logs.length, page: 0, pageSize: 20 },
    });
    const { rerender } = render(
      <RequestLogTable range={{ preset: "7d" }} refreshIntervalMs={0} />,
    );
    const rows = screen.getAllByRole("row").slice(1);
    expect(rows).toHaveLength(logs.length);
    const row = within(rows[0]);
    const model = row.getByTitle("model-alias → model-fast");
    expect(within(model.closest("td")!).getByText("Fast")).toHaveAttribute(
      "title",
      description,
    );
    expect(screen.getAllByText("Fast")).toHaveLength(1);
    expect(screen.queryByText("普通")).not.toBeInTheDocument();
    expect(row.getByText("$0.0200")).toBeInTheDocument();
    expect(row.getByText("推理 516")).toHaveClass("text-danger-text");

    rerender(
      <RequestLogTable
        range={{ preset: "7d" }}
        refreshIntervalMs={0}
        columns={["cost", "output"]}
      />,
    );
    expect(screen.queryByText("Fast")).not.toBeInTheDocument();
  });

  it.each([
    ["proxy", "Routed provider", "2"],
    ["codex_session", "Codex (Session)", "1"],
    ["codex_sidebar", "Codex (Sidebar)", "1"],
  ])(
    "explains Fast for %s without multiplying the stored total",
    (dataSource, providerName, costMultiplier) => {
      showDetail({ ...fast, dataSource, providerName, costMultiplier });
      const note = screen.getByText(description);
      expect(note).toBeVisible();
      expect(note).not.toHaveClass("truncate");
      expect(screen.getByText(/^合计/).nextElementSibling).toHaveTextContent(
        /^\$0\.0200$/,
      );
    },
  );

  it("shows an explicitly requested standard tier only as standard", () => {
    showDetail(standard);
    expect(screen.getByText("请求模式").nextElementSibling).toHaveTextContent(
      /^普通$/,
    );
    expect(screen.queryByText(description)).not.toBeInTheDocument();
  });

  it.each(unknown)("omits the tier in the detail for $requestId", (request) => {
    showDetail(request);
    expect(screen.queryByText("请求模式")).not.toBeInTheDocument();
    expect(screen.queryByText("普通")).not.toBeInTheDocument();
    expect(screen.queryByText(description)).not.toBeInTheDocument();
  });
});
