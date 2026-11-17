import React from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { SecurityPreferencesPanel } from "@/components/preferences/SecurityPreferencesPanel";
import type { AppSettings, SecurityStatus } from "@/lib/api";

const security = vi.hoisted(() => ({
  getStatus: vi.fn(),
  setPin: vi.fn(),
  removePin: vi.fn(),
  enableDbEncryption: vi.fn(),
  disableDbEncryption: vi.fn(),
  cancelPendingDbEncryption: vi.fn(),
  getDbEncryptionStatus: vi.fn(),
}));

vi.mock("@/lib/api", () => ({ api: { security } }));

describe("SecurityPreferencesPanel", () => {
  const defaultSettings: AppSettings = {
    theme: "system",
    font_size: 14,
    auto_scroll: true,
    code_theme: "github-dark",
    send_on_enter: true,
    spellcheck: true,
    pin_lock_enabled: true,
    touch_id_enabled: false,
    auto_lock_minutes: 0,
    strict_auth_mode: false,
    active_profile_id: "default",
  } as unknown as AppSettings;

  beforeEach(() => {
    vi.resetAllMocks();
  });

  it("shows weak encryption warning when DB encryption is configured with a numeric PIN", () => {
    const status: SecurityStatus = {
      pin_enabled: true,
      pin_lock_enabled: true,
      touch_id_enabled: false,
      biometric_available: false,
      biometric_label: "Touch ID",
      pin_kind: "numeric",
    };

    render(
      <SecurityPreferencesPanel
        dbSettings={defaultSettings}
        onSet={vi.fn()}
        onPatchDbSettings={vi.fn()}
        securityStatus={status}
        onSecurityStatusChange={vi.fn()}
        dbEncryptionStatus={{ configured: true, pending_restart: false, pending_action: "" }}
        onDbEncryptionStatusChange={vi.fn()}
      />
    );

    expect(screen.getByTestId("db-weak-pin-warning")).toBeInTheDocument();
    expect(screen.getByText("Weak database encryption secret")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Use a passphrase" })).toBeInTheDocument();
  });

  it("does not show weak secret warning when pin_kind is passphrase", () => {
    const status: SecurityStatus = {
      pin_enabled: true,
      pin_lock_enabled: true,
      touch_id_enabled: false,
      biometric_available: false,
      biometric_label: "Touch ID",
      pin_kind: "passphrase",
    };

    render(
      <SecurityPreferencesPanel
        dbSettings={defaultSettings}
        onSet={vi.fn()}
        onPatchDbSettings={vi.fn()}
        securityStatus={status}
        onSecurityStatusChange={vi.fn()}
        dbEncryptionStatus={{ configured: true, pending_restart: false, pending_action: "" }}
        onDbEncryptionStatusChange={vi.fn()}
      />
    );

    expect(screen.queryByTestId("db-weak-pin-warning")).not.toBeInTheDocument();
  });

  it("blocks enabling DB encryption when secret is numeric and fewer than 10 digits", async () => {
    const status: SecurityStatus = {
      pin_enabled: true,
      pin_lock_enabled: true,
      touch_id_enabled: false,
      biometric_available: false,
      biometric_label: "Touch ID",
      pin_kind: "numeric",
    };

    render(
      <SecurityPreferencesPanel
        dbSettings={defaultSettings}
        onSet={vi.fn()}
        onPatchDbSettings={vi.fn()}
        securityStatus={status}
        onSecurityStatusChange={vi.fn()}
        dbEncryptionStatus={{ configured: false, pending_restart: false, pending_action: "" }}
        onDbEncryptionStatusChange={vi.fn()}
      />
    );

    fireEvent.change(screen.getByPlaceholderText("Confirm with PIN or passphrase"), {
      target: { value: "123456" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Enable encryption" }));

    await waitFor(() => {
      expect(
        screen.getByText(
          "Numeric PIN is shorter than 10 digits. A passphrase is required for secure database encryption."
        )
      ).toBeInTheDocument();
    });
    expect(security.enableDbEncryption).not.toHaveBeenCalled();
  });
});
