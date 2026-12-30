// Development only (`npm run dev`, then `/#dev`): all building blocks in both appearances.
import { BrandMark } from "./icons";
import { Button, Choice, IconButton, Ring, SettingRow, TextField } from "./ui";

function Panel({ theme }: { theme: "dark" | "light" }) {
  return (
    <section data-theme={theme} className="dev-panel">
      <BrandMark />
      <div className="row">
        <Button kind="primary">Primary</Button>
        <Button kind="secondary" icon="pause">
          Secondary
        </Button>
        <Button>Ghost</Button>
        <Button kind="primary" disabled>
          Disabled
        </Button>
        <IconButton icon="settings" label="Settings" />
      </div>
      <SettingRow label="Label" value="Value" action={<Button kind="secondary">Change</Button>} />
      <Choice selected label="Selected" detail="Detail" onSelect={() => {}} />
      <Choice selected={false} label="Not selected" onSelect={() => {}} />
      <TextField label="Field" value="Text" onChange={() => {}} />
      <TextField label="Field" value="" onChange={() => {}} error="Message" />
      <progress max={100} value={64} />
      <div className="row">
        <Ring state="running" share={0.64} />
        <Ring state="running" share={null} />
        <Ring state="paused" share={0.38} />
        <Ring state="queued" share={null} />
        <Ring state="complete" share={1} />
      </div>
      <div className="banner">
        <div className="grow">
          <strong>Banner</strong>
          <p className="caption">Text of the banner.</p>
        </div>
        <Button kind="secondary">Action</Button>
      </div>
    </section>
  );
}

export function Dev() {
  return (
    <div className="dev">
      <Panel theme="dark" />
      <Panel theme="light" />
    </div>
  );
}
