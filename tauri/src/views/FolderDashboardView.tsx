import { useEffect, useMemo, useRef, useState, lazy, Suspense } from "react";
import { useNavigate } from "react-router-dom";
import {
  ArrowRight,
  Check,
  FileText,
  Lock,
  MessageSquare,
  Plus,
  RefreshCw,
  Sparkles,
  Target,
  Trash2,
} from "lucide-react";
import {
  api,
  type DashboardSummary,
  type LearningGoal,
  type LearningPathItem,
} from "../lib/api";
import { useScopedWorkspace, useScopedChat, useBubbleUpFlag } from "../lib/workspacePane";
import DashboardOmnibox from "../components/DashboardOmnibox";
import { useWorkspaceStore } from "../stores/workspaceStore";

const RoadmapPane = lazy(() =>
  import("./KnowledgeGraphView").then((m) => ({ default: m.RoadmapPane })),
);

function timeAgo(iso: string | undefined | null) {
  if (!iso) { return "now"; }
  const parsed = new Date(iso).getTime();
  if (isNaN(parsed)) { return "now"; }
  const diffMs = Date.now() - parsed;
  const minutes = Math.floor(diffMs / 60000);
  if (minutes < 1) { return "now"; }
  if (minutes < 60) { return `${minutes}m`; }
  const hours = Math.floor(minutes / 60);
  if (hours < 24) { return `${hours}h`; }
  return `${Math.floor(hours / 24)}d`;
}

/**
 * One metric folded into the header: a mono tabular count over a muted
 * caption, matching the workspace-tab count style used elsewhere in the
 * shell chrome. Renders as a button only when there is somewhere to go, so
 * zero-value metrics stay inert rather than advertising a dead click target.
 */
function MetricStat({
  label,
  value,
  onClick,
}: {
  label: string;
  value: string | number;
  onClick?: () => void;
}) {
  const isZero = value === 0 || value === "0";
  const content = (
    <span className="flex flex-col gap-px">
      <span
        className={`font-mono text-[15px] tabular-nums leading-none ${
          isZero ? "text-[var(--text-muted)]" : "text-[var(--text-primary)]"
        }`}
      >
        {value}
      </span>
      <span className="text-[10.5px] leading-none text-[var(--text-muted)]">{label}</span>
    </span>
  );
  if (onClick) {
    return (
      <button type="button" onClick={onClick} className="text-left">
        {content}
      </button>
    );
  }
  return content;
}

/**
 * Metrics folded into the header next to the workspace title, separated by a
 * hairline rule rather than living in their own strip. Buys the roadmap
 * canvas the vertical space the former stat cards took up.
 */
function MetricSummaryStrip({
  topics,
  sources,
  dueReview,
  activeGoals,
  onTopics,
  onDueReview,
}: {
  topics: number;
  sources: number;
  dueReview: number;
  activeGoals: number;
  onTopics?: () => void;
  onDueReview?: () => void;
}) {
  return (
    <div className="flex items-center gap-4">
      <MetricStat label="Topics" value={topics} onClick={onTopics} />
      <MetricStat label="Sources" value={sources} />
      <MetricStat label="Review" value={dueReview} onClick={onDueReview} />
      <MetricStat label="Goals" value={activeGoals} />
    </div>
  );
}

function QuickActionsCard({
  onNewChat,
  onNewNote,
  onUploadSource,
  onPractice,
}: {
  onNewChat: () => void;
  onNewNote: () => void;
  onUploadSource: () => void;
  onPractice: () => void;
}) {
  const actions: { label: string; icon: React.ReactNode; onClick: () => void }[] = [
    { label: "New chat", icon: <MessageSquare size={14} />, onClick: onNewChat },
    { label: "New note", icon: <FileText size={14} />, onClick: onNewNote },
    { label: "Upload source", icon: <Plus size={14} />, onClick: onUploadSource },
    { label: "Practice", icon: <Target size={14} />, onClick: onPractice },
  ];
  return (
    <div className="flex h-full flex-col px-[13px] py-[11px]">
      <h2 className="label-chrome mb-[7px]">Actions</h2>
      <div className="flex flex-col">
        {actions.map((action, i) => (
          <div key={action.label}>
            {i > 0 && <div className="h-px bg-[var(--surface-border)]" />}
            <button
              type="button"
              onClick={action.onClick}
              className="flex h-[29px] w-full items-center gap-2 text-left text-[var(--text-primary)]"
            >
              <span className="shrink-0 text-[var(--accent-color)]">{action.icon}</span>
              <span className="flex-1 truncate text-xs">{action.label}</span>
            </button>
          </div>
        ))}
      </div>
    </div>
  );
}

function EmptyStateActionCard({
  icon,
  title,
  description,
  actionLabel,
  onClick,
}: {
  icon: React.ReactNode;
  title: string;
  description: string;
  actionLabel: string;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      className="surface-card surface-card-interactive group flex h-full flex-col items-start rounded-xl p-4 text-left"
    >
      <div className="flex h-10 w-10 items-center justify-center rounded-xl bg-[rgba(var(--accent-color-rgb),0.12)] text-[var(--accent-color)]">
        {icon}
      </div>
      <div className="mt-4 text-sm font-semibold text-[var(--text-primary)]">{title}</div>
      <div className="mt-1 text-sm leading-6 text-[var(--text-secondary)]">{description}</div>
      <div className="mt-4 inline-flex items-center gap-1.5 text-sm font-medium text-[var(--accent-color)]">
        {actionLabel}
        <ArrowRight size={13} className="transition-transform group-hover:translate-x-0.5" />
      </div>
    </button>
  );
}

export default function FolderDashboardView() {
  const navigate = useNavigate();
  const { activeWorkspaceId, setActiveView, isSplitPane } = useScopedWorkspace();
  const { setActiveChatId } = useScopedChat();
  const includeDescendants = useBubbleUpFlag();
  const workspaces = useWorkspaceStore((state) => state.workspaces);

  const [summary, setSummary] = useState<DashboardSummary | null>(null);
  const [isLoading, setIsLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [activeContinueThreadId, setActiveContinueThreadId] = useState<string | null>(null);
  const roadmapSectionRef = useRef<HTMLDivElement | null>(null);

  const workspace = useMemo(
    () => workspaces.find((item) => item.id === activeWorkspaceId) ?? null,
    [workspaces, activeWorkspaceId],
  );

  useEffect(() => {
    if (!activeWorkspaceId) { return; }
    let cancelled = false;
    const workspaceId = activeWorkspaceId;
    // Defer the loading flips out of the effect body to satisfy the
    // react-hooks/set-state-in-effect rule. The microtask race (no spinner
    // for one tick) is acceptable.
    void Promise.resolve().then(() => {
      if (cancelled) { return; }
      setIsLoading(true);
      setError(null);
    });
    api.dashboard.getSummary(workspaceId, { includeDescendants })
      .then((next) => { if (!cancelled) { setSummary(next); } })
      .catch((err: unknown) => {
        if (!cancelled) {
          setSummary(null);
          setError(err instanceof Error ? err.message : String(err));
        }
      })
      .finally(() => { if (!cancelled) { setIsLoading(false); } });
    return () => { cancelled = true; };
  }, [activeWorkspaceId, includeDescendants]);

  function refreshSummary() {
    if (!activeWorkspaceId) { return; }
    setIsLoading(true);
    setError(null);
    api.dashboard.getSummary(activeWorkspaceId)
      .then(setSummary)
      .catch((err: unknown) => setError(err instanceof Error ? err.message : String(err)))
      .finally(() => setIsLoading(false));
  }

  if (!activeWorkspaceId) {
    return (
      <div className="flex h-full items-center justify-center px-6">
        <div className="surface-card max-w-lg rounded-xl p-6 text-center">
          <h1 className="text-xl font-semibold text-[var(--text-primary)]">No workspace selected</h1>
          <p className="mt-2 text-sm text-[var(--text-secondary)]">
            Pick a workspace to see your learning overview.
          </p>
        </div>
      </div>
    );
  }

  if (isLoading && !summary) {
    return (
      <div className="flex h-full items-center justify-center px-6">
        <div className="surface-card flex items-center gap-3 rounded-xl px-5 py-4 text-sm text-[var(--text-secondary)]">
          <RefreshCw size={16} className="animate-spin text-[var(--accent-color)]" />
          Loading…
        </div>
      </div>
    );
  }

  if (error && !summary) {
    return (
      <div className="flex h-full items-center justify-center px-6">
        <div className="max-w-lg rounded-2xl border border-red-500/20 bg-red-500/5 p-6">
          <h1 className="text-xl font-semibold text-[var(--text-primary)]">Dashboard unavailable</h1>
          <p className="mt-2 text-sm text-[var(--text-secondary)]">{error}</p>
          <button
            onClick={() => refreshSummary()}
            className="mt-4 inline-flex items-center gap-2 rounded-xl border border-[var(--border-color)] bg-[var(--bg-primary)] px-4 py-2 text-sm text-[var(--text-primary)] transition-colors hover:border-[var(--accent-color)]"
          >
            <RefreshCw size={14} />
            Try again
          </button>
        </div>
      </div>
    );
  }

  if (!summary) { return null; }

  const continueThreads = summary.continue_learning.slice(0, 4);
  const showWorkspaceWarmupState =
    summary.overview.sources === 0
    && summary.overview.chat_sessions <= 2
    && summary.overview.notes <= 1;

  return (
    <div className="flex h-full flex-col overflow-hidden">
      {/* Header: workspace name + metrics folded in + search */}
      <header className="border-b border-[var(--surface-border)] bg-[var(--surface)] px-4 py-3">
        <div className="flex flex-col gap-3 lg:flex-row lg:items-center lg:justify-between">
          <div className="flex min-w-0 items-center gap-4">
            <div className="min-w-0">
              <div className="label-chrome tracking-[0.12em]">
                Dashboard
              </div>
              <h1 className="mt-0.5 text-xl font-semibold tracking-[-0.01em] text-[var(--text-primary)]">
                {summary.workspace_name || workspace?.name || "Learning workspace"}
              </h1>
            </div>

            <div className="hidden h-[34px] w-px shrink-0 bg-[var(--surface-border)] lg:block" />

            <MetricSummaryStrip
              topics={summary.overview.topics}
              sources={summary.overview.sources}
              dueReview={summary.review.topics_due_for_review}
              activeGoals={summary.overview.active_goals}
              onTopics={summary.overview.topics > 0 ? () => navigate("/topics") : undefined}
              onDueReview={
                summary.review.topics_due_for_review > 0
                  ? () => navigate(
                    summary.review.route.path,
                    summary.review.route.state ? { state: summary.review.route.state } : undefined,
                  )
                  : undefined
              }
            />
          </div>

          <div className="flex flex-wrap items-center gap-2">
            <DashboardOmnibox />
          </div>
        </div>
      </header>

      {/* One panel, four columns separated by hairline dividers */}
      <div className="border-b border-[var(--surface-border)] px-4 py-3">
        <div className="surface-card grid overflow-hidden rounded-xl [grid-template-columns:minmax(0,1fr)_1px_minmax(0,0.85fr)_1px_minmax(0,0.85fr)_1px_minmax(0,1.25fr)]">
          <NextUpCard workspaceId={activeWorkspaceId} />
          <div className="bg-[var(--surface-border)]" />

          <GoalsCard
            workspaceId={activeWorkspaceId}
            includeDescendants={includeDescendants}
          />
          <div className="bg-[var(--surface-border)]" />

          <QuickActionsCard
            onNewChat={() => {
              if (isSplitPane) {
                setActiveChatId(null);
                setActiveView("chat");
              }
              navigate("/chat", { state: { createNewChat: true } });
            }}
            onNewNote={() => {
              if (isSplitPane) { setActiveView("notes"); }
              navigate("/notes");
            }}
            onUploadSource={() => {
              if (isSplitPane) { setActiveView("documents"); }
              navigate("/sources");
            }}
            onPractice={() => navigate(summary.review.route.path, summary.review.route.state ? { state: summary.review.route.state } : undefined)}
          />
          <div className="bg-[var(--surface-border)]" />

          <div className="flex flex-col px-[13px] py-[11px]">
            <div className="mb-[7px] flex items-center justify-between">
              <h2 className="label-chrome">
                Continue
              </h2>
              <button
                onClick={() => navigate("/history")}
                className="flex items-center gap-1 text-[10.5px] text-[var(--text-muted)] transition-colors hover:text-[var(--text-secondary)]"
              >
                History
                <ArrowRight size={10} />
              </button>
            </div>
            {continueThreads.length > 0 ? (
              <div className="flex flex-col">
                {continueThreads.map((item, i) => (
                  <div key={item.session_id}>
                    {i > 0 && <div className="h-px bg-[var(--surface-border)]" />}
                    <button
                      onClick={() => {
                        if (isSplitPane) {
                          setActiveChatId(item.session_id);
                          setActiveView("chat");
                        }
                        navigate(item.route.path, item.route.state ? { state: item.route.state } : undefined);
                      }}
                      onMouseEnter={() => setActiveContinueThreadId(item.session_id)}
                      onMouseLeave={() => setActiveContinueThreadId((current) => current === item.session_id ? null : current)}
                      onFocus={() => setActiveContinueThreadId(item.session_id)}
                      onBlur={() => setActiveContinueThreadId((current) => current === item.session_id ? null : current)}
                      className="group flex w-full items-baseline gap-2.5 py-1.5 text-left"
                    >
                      <div className="min-w-0 flex-1">
                        <div className="truncate text-xs font-medium text-[var(--text-primary)]">
                          {item.title}
                        </div>
                        {/* Always shown, clamped to a single line: the row's height
                            never depends on hover, so nothing below it can shift.
                            Hover only brightens the text. Reserving two hidden
                            lines instead left the list looking sparse. */}
                        <div
                          className={`mt-px truncate text-[11px] transition-colors duration-150 ${
                            activeContinueThreadId === item.session_id
                              ? "text-[var(--text-secondary)]"
                              : "text-[var(--text-muted)]"
                          }`}
                        >
                          {item.folder_name ? `${item.folder_name} · ` : ""}
                          {item.last_snippet || "No messages yet"}
                        </div>
                      </div>
                      <span className="shrink-0 font-mono text-[10px] tabular-nums text-[var(--text-muted)]">
                        {timeAgo(item.updated_at)}
                      </span>
                    </button>
                  </div>
                ))}
              </div>
            ) : (
              <div className="text-xs text-[var(--text-muted)]">Nothing to resume yet.</div>
            )}
          </div>
        </div>
      </div>

      {/* The two branches have opposite height needs: warm-up is a tall document
          that scrolls, while the roadmap must hand its height down so the canvas
          can fill it (and keep its floating dock on screen). overflow-y-auto
          rather than -hidden so a short window scrolls instead of clipping. */}
      <div
        className={`flex-1 min-h-0 overflow-y-auto bg-[var(--bg-base)] ${
          showWorkspaceWarmupState ? "" : "flex flex-col"
        }`}
      >
        {showWorkspaceWarmupState ? (
          <div className="px-4 py-4 sm:px-6">
            <section className="surface-card rounded-2xl bg-[linear-gradient(145deg,rgba(var(--accent-color-rgb),0.10),rgba(255,255,255,0)_45%),var(--surface)] p-5 sm:p-6">
              <div className="flex flex-col gap-6 xl:flex-row xl:items-start xl:justify-between">
                <div className="max-w-2xl">
                  <div className="label-chrome">
                    Workspace Warm-Up
                  </div>
                  <h2 className="mt-1 text-2xl font-semibold text-[var(--text-primary)]">
                    This workspace is ready for its first real pass.
                  </h2>
                  <p className="mt-3 text-sm leading-7 text-[var(--text-secondary)]">
                    You have the shell of a learning space, but not much material yet. Add a note, drop in source material,
                    or ask a concrete question here first. Once there is more to work with, the roadmap and review surfaces
                    will become much more useful.
                  </p>
                </div>

                <div className="surface-card grid gap-2 rounded-xl p-3 text-sm text-[var(--text-secondary)] sm:grid-cols-3 xl:min-w-[360px] xl:grid-cols-1">
                  <div>
                    <div className="label-chrome">Chats</div>
                    <div className="mt-1 text-lg font-semibold text-[var(--text-primary)]">{summary.overview.chat_sessions}</div>
                  </div>
                  <div>
                    <div className="label-chrome">Notes</div>
                    <div className="mt-1 text-lg font-semibold text-[var(--text-primary)]">{summary.overview.notes}</div>
                  </div>
                  <div>
                    <div className="label-chrome">Sources</div>
                    <div className="mt-1 text-lg font-semibold text-[var(--text-primary)]">{summary.overview.sources}</div>
                  </div>
                </div>
              </div>

              <div className="mt-6 grid gap-3 lg:grid-cols-3">
                <EmptyStateActionCard
                  icon={<MessageSquare size={18} />}
                  title="Start a focused thread"
                  description="Ask a concrete question or paste a real problem so the workspace has something worth building around."
                  actionLabel="Open chat"
                  onClick={() => {
                    if (isSplitPane) {
                      setActiveChatId(null);
                      setActiveView("chat");
                    }
                    navigate("/chat", { state: { createNewChat: true } });
                  }}
                />
                <EmptyStateActionCard
                  icon={<FileText size={18} />}
                  title="Add notes or source material"
                  description="Capture a note, import a document, or save a source so the dashboard has actual material to reason about."
                  actionLabel="Open library"
                  onClick={() => {
                    if (isSplitPane) { setActiveView("notes"); }
                    navigate("/notes");
                  }}
                />
                <EmptyStateActionCard
                  icon={<Sparkles size={18} />}
                  title="Run analysis later"
                  description="Once the workspace has a few notes, sources, or richer chats, run analysis to generate a roadmap that is worth exploring."
                  actionLabel="Open knowledge view"
                  onClick={() => {
                    if (isSplitPane) { setActiveView("graph"); }
                    navigate("/graph");
                  }}
                />
              </div>
            </section>
          </div>
        ) : (
          <div ref={roadmapSectionRef} className="flex min-h-0 flex-1 flex-col">
            <Suspense fallback={<div className="flex-1 p-4 text-sm text-[var(--text-muted)]">Loading…</div>}>
              <RoadmapPane hideSidebar fillHeight />
            </Suspense>
          </div>
        )}
      </div>
    </div>
  );
}

/**
 * "What to learn next" — the readiness-ranked concept list.
 *
 * The knowledge graph already knew which concepts are unblocked (their
 * prerequisites are reviewed) and which are not; until now nothing rendered
 * that, so the graph was a map you looked at rather than something that told
 * you where to go. This turns it into an answer with a way to act on it.
 */
function NextUpCard({ workspaceId }: { workspaceId: string }) {
  const navigate = useNavigate();
  // `null` means "not answered yet", which is the state on first paint and
  // again whenever the workspace changes. Deriving loading from the data
  // instead of a separate flag keeps the effect free of a synchronous
  // setState, and avoids flashing the empty state before the call returns.
  const [items, setItems] = useState<LearningPathItem[] | null>(null);

  useEffect(() => {
    if (!workspaceId) { return; }
    let cancelled = false;
    api.graph
      .getLearningPath(workspaceId)
      .then((list) => { if (!cancelled) { setItems(list); } })
      // The panel is additive: a graph that has not been analysed yet should
      // render as "nothing to suggest", never as a broken dashboard.
      .catch(() => { if (!cancelled) { setItems([]); } });
    return () => {
      cancelled = true;
      // A pending response for the previous workspace must not land as this
      // one's answer.
      setItems(null);
    };
  }, [workspaceId]);

  return (
    <div className="px-[13px] py-[11px]">
      <div className="mb-[7px] flex items-center justify-between">
        <h2 className="label-chrome">Learn next</h2>
        <button
          onClick={() => navigate("/topics")}
          className="flex items-center gap-1 text-[10.5px] text-[var(--text-muted)] transition-colors hover:text-[var(--text-secondary)]"
        >
          All
          <ArrowRight size={10} />
        </button>
      </div>

      {items === null ? (
        <p className="py-3 text-[11px] text-[var(--text-muted)]">Loading…</p>
      ) : items.length === 0 ? (
        <p className="py-3 text-[11px] leading-relaxed text-[var(--text-muted)]">
          Nothing to suggest yet. Analyse a workspace to build its concept map,
          and the next thing to learn shows up here.
        </p>
      ) : (
        <div className="flex flex-col">
          {items.map((item, i) => {
            const blocked = item.unmet_prereqs > 0;
            return (
              <div key={item.concept_id}>
                {i > 0 && <div className="h-px bg-[var(--surface-border)]" />}
                <button
                  type="button"
                  // A blocked concept still navigates — seeing why it is
                  // blocked is useful; it just is not presented as the next step.
                  onClick={() =>
                    navigate(`/practice?tab=review&concept=${encodeURIComponent(item.concept_id)}`)
                  }
                  className="group flex h-[29px] w-full items-center gap-2 text-left"
                >
                  <span className="w-3.5 shrink-0 font-mono text-[10px] tabular-nums text-[var(--text-muted)]">
                    {String(i + 1).padStart(2, "0")}
                  </span>
                  <span className="min-w-0 flex-1 truncate text-xs text-[var(--text-primary)]">
                    {item.concept_name}
                  </span>
                  {blocked ? (
                    <Lock size={11} className="shrink-0 text-[var(--text-muted)]" />
                  ) : (
                    <span className="shrink-0 font-mono text-[10px] tabular-nums text-[var(--accent-color)]">
                      {item.due_cards > 0 ? item.due_cards : item.total_cards}
                    </span>
                  )}
                  <span className="hidden shrink-0 text-[10px] text-[var(--text-muted)] sm:inline">
                    {blocked ? "blocked" : "due"}
                  </span>
                </button>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}

function GoalsCard({
  workspaceId,
  includeDescendants,
}: {
  workspaceId: string;
  includeDescendants: boolean;
}) {
  const workspaces = useWorkspaceStore((s) => s.workspaces);
  const [goals, setGoals] = useState<LearningGoal[]>([]);
  const [showCreate, setShowCreate] = useState(false);
  const [newTitle, setNewTitle] = useState("");

  useEffect(() => {
    if (!workspaceId) { return; }
    let cancelled = false;
    api.learningGoal
      .list(workspaceId, { includeDescendants, includeAncestors: true })
      .then((list) => { if (!cancelled) { setGoals(list); } })
      .catch(() => {});
    return () => { cancelled = true; };
  }, [workspaceId, includeDescendants]);

  const workspaceNameById = useMemo(() => {
    const map = new Map<string, string>();
    for (const w of workspaces) { map.set(w.id, w.name); }
    return map;
  }, [workspaces]);

  async function createGoal() {
    const title = newTitle.trim();
    if (!title || !workspaceId) { return; }
    const goal = await api.learningGoal.create(workspaceId, title);
    setGoals((prev) => [goal, ...prev]);
    setNewTitle("");
    setShowCreate(false);
  }

  async function toggleComplete(goal: LearningGoal) {
    const next = !goal.is_completed;
    await api.learningGoal.update(goal.id, {
      is_completed: next,
      progress: next ? 1.0 : 0,
    });
    setGoals((prev) =>
      prev.map((g) =>
        g.id === goal.id ? { ...g, is_completed: next, progress: next ? 1 : 0 } : g,
      ),
    );
  }

  const incomplete = goals.filter((g) => !g.is_completed);
  const complete = goals.filter((g) => g.is_completed);

  async function deleteGoal(id: string) {
    await api.learningGoal.delete(id);
    setGoals((prev) => prev.filter((g) => g.id !== id));
  }

  return (
    <div className="flex min-h-0 flex-col px-[13px] py-[11px]">
      <div className="mb-[7px] flex items-center justify-between">
        <h2 className="label-chrome">Goals</h2>
        <button
          onClick={() => setShowCreate(true)}
          className="flex items-center gap-1 text-[10.5px] text-[var(--text-muted)] transition-colors hover:text-[var(--text-secondary)]"
        >
          <Plus size={10} /> New
        </button>
      </div>

      <div className="flex min-h-0 max-h-[220px] flex-col overflow-y-auto">
        {showCreate && (
          <div className="mb-1.5 rounded-lg border border-[var(--accent-color)]/40 bg-[var(--bg-elevated)] p-2">
            <input
              autoFocus
              value={newTitle}
              onChange={(e) => setNewTitle(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") { void createGoal(); }
                if (e.key === "Escape") { setShowCreate(false); setNewTitle(""); }
              }}
              onBlur={() => { if (!newTitle.trim()) { setShowCreate(false); } }}
              placeholder="Goal title…"
              className="w-full bg-transparent text-xs text-[var(--text-primary)] outline-none placeholder:text-[var(--text-muted)]"
            />
          </div>
        )}

        {goals.length === 0 && !showCreate && (
          <div className="flex flex-col items-center gap-1.5 px-1 py-6 text-center">
            <Target size={18} className="text-[var(--text-muted)]" />
            <p className="text-[11px] text-[var(--text-muted)]">No goals yet</p>
            <button
              onClick={() => setShowCreate(true)}
              className="text-[11px] text-[var(--accent-color)] hover:underline"
            >
              Add your first goal
            </button>
          </div>
        )}

        {incomplete.map((goal, i) => (
          <div key={goal.id}>
            {i > 0 && <div className="h-px bg-[var(--surface-border)]" />}
            <GoalRow
              goal={goal}
              inheritedFrom={
                goal.workspace_id !== workspaceId
                  ? workspaceNameById.get(goal.workspace_id) ?? "parent"
                  : null
              }
              onToggle={() => toggleComplete(goal)}
              onDelete={() => deleteGoal(goal.id)}
            />
          </div>
        ))}

        {complete.length > 0 && (
          <div className="mt-1 border-t border-[var(--surface-border)] pt-1">
            <div className="pb-1 text-[9px] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
              Completed · {complete.length}
            </div>
            {complete.map((goal) => (
              <GoalRow
                key={goal.id}
                goal={goal}
                inheritedFrom={
                  goal.workspace_id !== workspaceId
                    ? workspaceNameById.get(goal.workspace_id) ?? "parent"
                    : null
                }
                onToggle={() => toggleComplete(goal)}
                onDelete={() => deleteGoal(goal.id)}
                dim
              />
            ))}
          </div>
        )}
      </div>
    </div>
  );
}

function GoalRow({
  goal, onToggle, onDelete, dim = false, inheritedFrom = null,
}: {
  goal: LearningGoal;
  onToggle: () => void;
  onDelete: () => void;
  dim?: boolean;
  inheritedFrom?: string | null;
}) {
  const readOnly = inheritedFrom !== null;
  return (
    <div
      className={`group flex h-[29px] items-center gap-2 ${dim ? "opacity-60" : ""}`}
      title={inheritedFrom ? `Inherited from ${inheritedFrom}` : undefined}
    >
      <button
        onClick={onToggle}
        disabled={readOnly}
        className={`flex h-3.5 w-3.5 shrink-0 items-center justify-center rounded-full border transition-colors ${
          goal.is_completed
            ? "border-green-500 bg-green-500"
            : "border-[var(--border-color)] hover:border-[var(--accent-color)]"
        } ${readOnly ? "cursor-not-allowed opacity-60" : ""}`}
      >
        {goal.is_completed && <Check size={9} className="text-white" />}
      </button>
      <span className={`flex-1 truncate text-xs text-[var(--text-primary)] ${goal.is_completed ? "line-through" : ""}`}>
        {goal.title}
      </span>
      {inheritedFrom && (
        <span className="rounded border border-[var(--border-color)] px-1 py-px text-[9px] uppercase tracking-wide text-[var(--text-muted)]">
          {inheritedFrom}
        </span>
      )}
      {!readOnly && (
        <button
          onClick={onDelete}
          aria-label="Delete goal"
          className="opacity-0 transition-opacity group-hover:opacity-100 text-[var(--text-muted)] hover:text-red-400"
        >
          <Trash2 size={11} />
        </button>
      )}
    </div>
  );
}
