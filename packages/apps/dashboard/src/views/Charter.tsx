import { createEffect, createResource, createSignal, Index, Match, Show, Switch } from "solid-js";
import { errorText, fetchCharter, MAX_RULE_LEN, saveCharter, validateCharter } from "../api";
import { Icon } from "../icons";
import { FetchError, Loading, Panel, safe, toast } from "../ui";

export default function Charter() {
  const [loaded, { refetch }] = createResource(fetchCharter);
  const [rules, setRules] = createSignal<string[]>([]);
  const [saving, setSaving] = createSignal(false);

  // Seed the editor from the server, and re-seed after a reset/refetch.
  createEffect(() => {
    const fromServer = safe(loaded);
    if (fromServer) setRules(fromServer.length > 0 ? [...fromServer] : [""]);
  });

  const problem = () => validateCharter(rules());
  const dirty = () => JSON.stringify(rules()) !== JSON.stringify(safe(loaded) ?? []);

  const update = (index: number, text: string) =>
    setRules(rules().map((r, i) => (i === index ? text : r)));

  const add = () => setRules([...rules(), ""]);

  const remove = (index: number) => setRules(rules().filter((_, i) => i !== index));

  // Rules run to 500 characters; grow the box instead of clipping them.
  const autosize = (el: HTMLTextAreaElement) => {
    const fit = () => {
      el.style.height = "auto";
      el.style.height = `${el.scrollHeight}px`;
    };
    el.addEventListener("input", fit);
    queueMicrotask(fit);
  };

  const move = (index: number, delta: number) => {
    const next = [...rules()];
    const target = index + delta;
    if (target < 0 || target >= next.length) return;
    [next[index], next[target]] = [next[target], next[index]];
    setRules(next);
  };

  async function save() {
    const invalid = problem();
    if (invalid) {
      toast("error", invalid);
      return;
    }
    setSaving(true);
    try {
      await saveCharter(rules());
      toast("success", "Charter saved.");
      void refetch();
    } catch (e) {
      toast("error", `Save failed — ${errorText(e)}`);
    } finally {
      setSaving(false);
    }
  }

  return (
    <Panel
      title="Communication charter"
      actions={
        <>
          <button class="btn" type="button" onClick={() => void refetch()} disabled={saving()}>
            <Icon name="refresh" size={16} />
            Reset
          </button>
          <button
            class="btn primary"
            type="button"
            onClick={() => void save()}
            disabled={saving() || !dirty() || problem() !== null}
          >
            <Icon name="check" size={16} />
            {saving() ? "Saving…" : "Save charter"}
          </button>
        </>
      }
    >
      <Switch>
        <Match when={loaded.loading && !safe(loaded)}>
          <Loading what="the charter" />
        </Match>
        <Match when={loaded.error}>
          <div class="panel-body">
            <FetchError what="the charter" error={loaded.error} />
          </div>
        </Match>
        <Match when={safe(loaded)}>
          <>
            <div class="panel-body">
              <p class="muted">
                The team's own async-communication rules. Every nudge cites them, so the bot
                enforces your norms rather than its own opinions.
              </p>
            </div>
            <ul class="rows">
              <Index each={rules()}>
                {(rule, index) => (
                  <li>
                    <span class="ordinal">{index + 1}</span>
                    <div class="row-main">
                      <textarea
                        ref={autosize}
                        rows={2}
                        value={rule()}
                        placeholder="Give context immediately — explain what you need in the first message."
                        aria-label={`Rule ${index + 1}`}
                        onInput={(e) => update(index, e.currentTarget.value)}
                      />
                      <div class="row-meta">
                        <span classList={{ "err-text": rule().length > MAX_RULE_LEN }}>
                          {rule().length} / {MAX_RULE_LEN}
                        </span>
                      </div>
                    </div>
                    <div class="row-actions">
                      <button
                        class="btn icon-only"
                        type="button"
                        aria-label={`Move rule ${index + 1} up`}
                        disabled={index === 0}
                        onClick={() => move(index, -1)}
                      >
                        <Icon name="up" size={16} />
                      </button>
                      <button
                        class="btn icon-only"
                        type="button"
                        aria-label={`Move rule ${index + 1} down`}
                        disabled={index === rules().length - 1}
                        onClick={() => move(index, 1)}
                      >
                        <Icon name="down" size={16} />
                      </button>
                      <button
                        class="btn icon-only danger"
                        type="button"
                        aria-label={`Remove rule ${index + 1}`}
                        disabled={rules().length === 1}
                        onClick={() => remove(index)}
                      >
                        <Icon name="trash" size={16} />
                      </button>
                    </div>
                  </li>
                )}
              </Index>
            </ul>
            <div class="panel-body spread">
              <button class="btn" type="button" onClick={add}>
                <Icon name="plus" size={16} />
                Add rule
              </button>
              <Show when={problem()} fallback={<span class="hint">{rules().length} rules</span>}>
                {(message) => <span class="err-text">{message()}</span>}
              </Show>
            </div>
          </>
        </Match>
      </Switch>
    </Panel>
  );
}
