import React from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { useWorkspaceStore } from "@/stores/workspaceStore";
import FolderDashboardView from "@/views/FolderDashboardView";

const mocks = vi.hoisted(() => ({
  getSummary: vi.fn(),
  quickSearchQuery: vi.fn(() => Promise.resolve([])),
  getQuickSearchContext: vi.fn(() => Promise.resolve({ preferred_workspace_id: null })),
  getAdvancedSettings: vi.fn(() => Promise.resolve({
    quick_search_workspace_scope: null,
    quick_search_type_filters: null,
  })),
  updateOneSetting: vi.fn(() => Promise.resolve()),
  listWorkspaces: vi.fn(() => Promise.resolve([])),
  getLayout: vi.fn(),
  setLayout: vi.fn(),
  resetLayout: vi.fn(),
  listGoals: vi.fn(() => Promise.resolve([])),
  getLearningPath: vi.fn((): Promise<unknown[]> => Promise.resolve([])),
  createGoal: vi.fn(),
  updateGoal: vi.fn(),
  deleteGoal: vi.fn(),
}));

vi.mock("@/lib/api", () => ({
  setIpcWorkspaceContextProvider: vi.fn(),
  api: {
    dashboard: {
      getSummary: mocks.getSummary,
      getLayout: mocks.getLayout,
      setLayout: mocks.setLayout,
      resetLayout: mocks.resetLayout,
    },
    learningGoal: {
      list: mocks.listGoals,
      create: mocks.createGoal,
      update: mocks.updateGoal,
      delete: mocks.deleteGoal,
    },
    quickSearch: {
      query: mocks.quickSearchQuery,
      getContext: mocks.getQuickSearchContext,
    },
    settings: {
      getAdvanced: mocks.getAdvancedSettings,
      updateOne: mocks.updateOneSetting,
    },
    workspace: {
      list: mocks.listWorkspaces,
    },
    graph: {
      getLearningPath: mocks.getLearningPath,
    },
  },
}));

vi.mock("@/lib/workspacePane", () => ({
  useScopedWorkspace: () => ({
    activeWorkspaceId: "ws-1",
    isSplitPane: false,
    setActiveView: vi.fn(),
  }),
  useScopedChat: () => ({
    activeChatId: null,
    setActiveChatId: vi.fn(),
    isSplitPane: false,
  }),
  useBubbleUpFlag: () => false,
}));

// FolderDashboardView only ever needs RoadmapPane to mount; it does not
// exercise the graph view's own data flow. Mocking it here avoids having to
// grow this file's @/lib/api mock to cover KnowledgeGraphView's much larger
// surface (aiModel, background jobs, refresh tasks, etc.) just to satisfy a
// component this test isn't actually testing.
vi.mock("@/views/KnowledgeGraphView", () => ({
  RoadmapPane: () => <div data-testid="roadmap-pane-stub" />,
}));

const mockNavigate = vi.fn();

vi.mock("react-router-dom", async () => {
  const actual = await vi.importActual<typeof import("react-router-dom")>("react-router-dom");
  return {
    ...actual,
    useNavigate: () => mockNavigate,
  };
});

describe("FolderDashboardView", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    useWorkspaceStore.setState({
      workspaces: [
        {
          id: "ws-1",
          name: "Linux",
          description: "",
          prompt_instructions: "",
          topic_signature: {
            auto_detected_tags: [],
            custom_tags: [],
            excluded_tags: [],
            intent_patterns: [],
            generated_at: null,
            message_count_at_gen: null,
            ollama_enriched: false,
          },
          signature_updated_at: null,
          is_hidden: false,
          created_at: "2026-04-01T10:00:00Z",
          updated_at: "2026-04-06T10:00:00Z",
          parent_workspace_id: null,
    icon: "", order_index: 0, last_message_at: null, survey_data: null
        },
      ],
      activeWorkspaceId: "ws-1",
    });

    mocks.getLayout.mockResolvedValue({
      version: 1,
      sections: [
        { id: "learning_activity", hidden: false },
      ],
    });
    mocks.setLayout.mockResolvedValue(undefined);
    mocks.resetLayout.mockResolvedValue({ version: 1, sections: [] });
    mocks.getSummary.mockResolvedValue({
      workspace_id: "ws-1",
      workspace_name: "Linux",
      overview: {
        chat_sessions: 8,
        notes: 4,
        sources: 3,
        concepts: 12,
        flashcards: 9,
        active_goals: 2,
        completed_goals: 1,
      },
      continue_learning: [
        {
          session_id: "session-1",
          title: "cgroups vs namespaces",
          folder_id: "proj-1",
          folder_name: "Containers",
          updated_at: "2026-04-06T09:00:00Z",
          message_count: 4,
          last_snippet: "Let me know once you've checked the unshare flags.",
          last_role: "assistant",
          route: { path: "/chat/session-1", state: null },
        },
        {
          session_id: "session-2",
          title: "Rootless container setup",
          folder_id: "proj-1",
          folder_name: "Containers",
          updated_at: "2026-04-06T08:30:00Z",
          message_count: 7,
          last_snippet: "Rootless containers still need subordinate UID and GID ranges configured.",
          last_role: "assistant",
          route: { path: "/chat/session-2", state: null },
        },
      ],
      review: {
        due_today: 5,
        total_cards: 9,
        learned: 6,
        avg_ease: 2.4,
        route: { path: "/review-topics", state: null },
        topics_due_for_review: 3,
        top_due_topic: "PID namespaces",
      },
    });
  });

  it("renders the slim dashboard without the old map/practice tabs", async () => {
    render(
      <MemoryRouter>
        <FolderDashboardView />
      </MemoryRouter>,
    );

    await waitFor(() => {
      expect(mocks.getSummary).toHaveBeenCalledWith("ws-1", { includeDescendants: false });
    });

    expect(await screen.findByText("Continue")).toBeInTheDocument();
    expect(screen.getByText("cgroups vs namespaces")).toBeInTheDocument();
    expect(screen.getByText("Rootless container setup")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Ask" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Map/ })).not.toBeInTheDocument();

    // The retired AI-scored sections must not render.
    expect(screen.queryByText("Knowledge Health")).not.toBeInTheDocument();
    expect(screen.queryByText("Quick Quizzes")).not.toBeInTheDocument();
    expect(screen.queryByText("Suggested Next Steps")).not.toBeInTheDocument();
    expect(screen.queryByText("Weak Topics")).not.toBeInTheDocument();
    expect(screen.queryByText("Goals In Motion")).not.toBeInTheDocument();
  });

  it("navigates to /chat with createNewChat and searchQuery when search is executed", async () => {
    render(
      <MemoryRouter>
        <FolderDashboardView />
      </MemoryRouter>,
    );

    await waitFor(() => {
      expect(mocks.getSummary).toHaveBeenCalledWith("ws-1", { includeDescendants: false });
    });

    const searchInput = screen.getByPlaceholderText("Search or ask anything...");
    fireEvent.change(searchInput, { target: { value: "hello local AI" } });

    const askButton = screen.getByRole("button", { name: "Ask" });
    fireEvent.click(askButton);

    expect(mockNavigate).toHaveBeenCalledWith("/chat", {
      state: {
        createNewChat: true,
        searchQuery: "hello local AI",
      },
    });
  });

  it("keeps the continue-learning snippet visible so hover cannot shift the layout", async () => {
    render(
      <MemoryRouter>
        <FolderDashboardView />
      </MemoryRouter>,
    );

    await waitFor(() => {
      expect(mocks.getSummary).toHaveBeenCalledWith("ws-1", { includeDescendants: false });
    });

    // The snippet is always visible and clamped to one line, so hovering cannot
    // change the row's height and shove the rest of the page around. Hover only
    // brightens the text.
    const snippet = screen.getByText(/Let me know once you've checked the unshare flags\./);
    expect(snippet).toHaveClass("text-[var(--text-muted)]");

    const row = screen.getByRole("button", { name: /cgroups vs namespaces/i });
    fireEvent.mouseEnter(row);

    expect(snippet).toHaveClass("text-[var(--text-secondary)]");

    fireEvent.mouseLeave(row);

    expect(snippet).toHaveClass("text-[var(--text-muted)]");
  });

  it("shows a warm-up default state for sparse workspaces", async () => {
    mocks.getSummary.mockResolvedValueOnce({
      workspace_id: "ws-1",
      workspace_name: "Bash",
      overview: {
        chat_sessions: 1,
        notes: 0,
        sources: 0,
        concepts: 9,
        flashcards: 0,
        active_goals: 0,
        completed_goals: 0,
      },
      continue_learning: [
        {
          session_id: "session-1",
          title: "Find & Sort Lines, Print Counts",
          folder_id: null,
          folder_name: null,
          updated_at: "2026-06-05T18:53:00Z",
          message_count: 2,
          last_snippet: "Start with find and pipe the results into awk.",
          last_role: "assistant",
          route: { path: "/chat/session-1", state: null },
        },
      ],
      review: {
        due_today: 0,
        total_cards: 0,
        learned: 0,
        avg_ease: 0,
        route: { path: "/review-topics", state: null },
        topics_due_for_review: 0,
        top_due_topic: null,
      },
    });

    render(
      <MemoryRouter>
        <FolderDashboardView />
      </MemoryRouter>,
    );

    expect(await screen.findByText("Workspace Warm-Up")).toBeInTheDocument();
    expect(screen.getByText("This workspace is ready for its first real pass.")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Open chat/i })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Open library/i })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Open knowledge view/i })).toBeInTheDocument();
  });

  describe("Learn Next", () => {
    function pathItem(overrides: Record<string, unknown>) {
      return {
        concept_id: "c-1",
        concept_name: "Backpropagation",
        concept_description: "",
        hierarchy_path: "Neural Nets > Training",
        met_prereqs: 0,
        unmet_prereqs: 0,
        due_cards: 0,
        total_cards: 3,
        unlocks: 0,
        readiness: 100,
        ...overrides,
      };
    }

    it("lists the concepts the graph says to learn next", async () => {
      mocks.getLearningPath.mockResolvedValue([
        pathItem({ concept_id: "c-1", concept_name: "Backpropagation" }),
        pathItem({ concept_id: "c-2", concept_name: "Attention", unmet_prereqs: 1 }),
      ]);

      render(
        <MemoryRouter>
          <FolderDashboardView />
        </MemoryRouter>,
      );

      expect(await screen.findByText("Backpropagation")).toBeInTheDocument();
      expect(screen.getByText("Attention")).toBeInTheDocument();
    });

    it("says why a concept is blocked rather than just ranking it lower", async () => {
      mocks.getLearningPath.mockResolvedValue([
        pathItem({ concept_name: "Attention", unmet_prereqs: 2 }),
      ]);

      render(
        <MemoryRouter>
          <FolderDashboardView />
        </MemoryRouter>,
      );

      // Blocked concepts show a lock icon and a "blocked" label instead of a
      // due-count, rather than prose explaining the prerequisite count.
      expect(await screen.findByText("Attention")).toBeInTheDocument();
      expect(screen.getByText("blocked")).toBeInTheDocument();
    });

    it("reports due cards on a ready concept", async () => {
      mocks.getLearningPath.mockResolvedValue([
        pathItem({ due_cards: 4 }),
      ]);

      render(
        <MemoryRouter>
          <FolderDashboardView />
        </MemoryRouter>,
      );

      expect(await screen.findByText("4")).toBeInTheDocument();
      expect(screen.getByText("due")).toBeInTheDocument();
    });

    it("starts a review session scoped to the chosen concept", async () => {
      // The concept id must reach /practice as a param, or the user lands on
      // an unfiltered review and the recommendation is lost.
      mocks.getLearningPath.mockResolvedValue([pathItem({ concept_id: "c-42" })]);

      render(
        <MemoryRouter>
          <FolderDashboardView />
        </MemoryRouter>,
      );

      fireEvent.click(await screen.findByRole("button", { name: /Backpropagation/ }));
      expect(mockNavigate).toHaveBeenCalledWith("/practice?tab=review&concept=c-42");
    });

    it("degrades to an empty state when the graph has not been analysed", async () => {
      // A workspace with no concept map must not break the dashboard.
      mocks.getLearningPath.mockRejectedValue(new Error("no concepts"));

      render(
        <MemoryRouter>
          <FolderDashboardView />
        </MemoryRouter>,
      );

      expect(await screen.findByText(/Nothing to suggest yet/)).toBeInTheDocument();
    });
  });
});
