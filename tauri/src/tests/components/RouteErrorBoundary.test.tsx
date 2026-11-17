import React, { useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { RouteErrorBoundary } from "@/components/RouteErrorBoundary";

const mocks = vi.hoisted(() => ({
  logFrontendEvent: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("@/lib/api", () => ({
  api: {
    logs: {
      logFrontendEvent: mocks.logFrontendEvent,
    },
  },
}));

function Bomb({ shouldThrow, message }: { shouldThrow: boolean; message?: string }) {
  if (shouldThrow) {
    throw new Error(message || "Test boom");
  }
  return <div>Safe child content</div>;
}

describe("RouteErrorBoundary", () => {
  const originalError = console.error;
  beforeEach(() => {
    vi.clearAllMocks();
    // Suppress React boundary error logging in test output
    console.error = vi.fn();
  });

  afterEach(() => {
    console.error = originalError;
  });

  it("renders children when no error occurs", () => {
    render(
      <RouteErrorBoundary>
        <div>Normal content</div>
      </RouteErrorBoundary>
    );
    expect(screen.getByText("Normal content")).toBeInTheDocument();
  });

  it("catches error, logs it via api.logs.logFrontendEvent, and renders fallback UI", () => {
    render(
      <RouteErrorBoundary>
        <Bomb shouldThrow={true} message="Crash on load" />
      </RouteErrorBoundary>
    );

    expect(screen.getByText("Something went wrong in this view")).toBeInTheDocument();
    expect(screen.getByText("Crash on load")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /try again/i })).toBeInTheDocument();

    expect(mocks.logFrontendEvent).toHaveBeenCalledTimes(1);
    expect(mocks.logFrontendEvent).toHaveBeenCalledWith(
      "error",
      "RouteErrorBoundary",
      "Crash on load",
      expect.stringContaining("componentStack")
    );
  });

  it("renders custom fallback prop when provided", () => {
    render(
      <RouteErrorBoundary fallback={<div>Custom failure notice</div>}>
        <Bomb shouldThrow={true} />
      </RouteErrorBoundary>
    );

    expect(screen.getByText("Custom failure notice")).toBeInTheDocument();
    expect(screen.queryByText("Something went wrong in this view")).not.toBeInTheDocument();
  });

  it("resets boundary when 'Try again' button is clicked", () => {
    function Parent() {
      const [shouldExplode, setShouldExplode] = useState(true);
      return (
        <RouteErrorBoundary onReset={() => setShouldExplode(false)}>
          <Bomb shouldThrow={shouldExplode} />
        </RouteErrorBoundary>
      );
    }

    render(<Parent />);
    expect(screen.getByText("Something went wrong in this view")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: /try again/i }));
    expect(screen.getByText("Safe child content")).toBeInTheDocument();
  });
});
