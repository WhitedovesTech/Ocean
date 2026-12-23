import { describe, expect, it } from "vite-plus/test";
import { providerAuthReturnUrl } from "./providerAuthReturnUrl.ts";

describe("provider auth return destinations", () => {
  it.each(["ocean"])("returns to %s Welcome and the selected settings instance", (scheme) => {
    expect(providerAuthReturnUrl(`${scheme}://app/welcome?code=secret#agents:machine-id`)).toBe(
      `${scheme}://app/welcome#agents:machine-id`,
    );
    expect(
      providerAuthReturnUrl(`${scheme}://app/settings/providers?instanceId=work&code=secret`),
    ).toBe(`${scheme}://app/settings/providers?instanceId=work`);
  });
  it("accepts loopback and explicitly configured hosted origins, rejecting app.ocean.example.com and others", () => {
    expect(providerAuthReturnUrl("http://127.0.0.1:5733/settings/providers?instanceId=work")).toBe(
      "http://127.0.0.1:5733/settings/providers?instanceId=work",
    );
    expect(
      providerAuthReturnUrl("https://app.ocean.example.com/welcome#agents:machine-id"),
    ).toBeUndefined();
    expect(
      providerAuthReturnUrl("https://app.example.test/welcome#agents:machine-id"),
    ).toBeUndefined();
    expect(
      providerAuthReturnUrl(
        "https://app.example.test/welcome#agents:machine-id",
        "https://app.example.test",
      ),
    ).toBe("https://app.example.test/welcome#agents:machine-id");
    expect(
      providerAuthReturnUrl("https://attacker.example/welcome", "https://app.example.test"),
    ).toBeUndefined();
  });
  it.each([
    "ocean://attacker/welcome",
    "ocean://app/welcome/../evil",
    "https://attacker.example/welcome",
  ])("rejects %s", (url) => expect(providerAuthReturnUrl(url)).toBeUndefined());
});
