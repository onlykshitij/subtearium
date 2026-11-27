use leptos::prelude::*;
use crate::app::components::toggle::Toggle;
use crate::server::state::LyricSource;

/// Enabled sources in priority order, then the disabled ones.
#[component]
pub fn SourceList(
    #[prop(into)] label: String,
    value: RwSignal<Vec<LyricSource>>,
) -> impl IntoView {
    let swap = move |i: usize, j: usize| value.update(|v| if i < j && j < v.len() { v.swap(i, j) });

    view! {
        <div class="form-group">
            <label>{label}</label>
            {move || {
                let enabled = value.get();
                let last = enabled.len().saturating_sub(1);
                let disabled = LyricSource::ALL.into_iter().filter(|s| !enabled.contains(s)).map(|s| (s, None));
                enabled.iter().enumerate().map(|(i, s)| (*s, Some(i))).chain(disabled).map(|(source, pos)| view! {
                    <div class="source-row">
                        <Toggle
                            label=source.name()
                            value=pos.is_some()
                            // keeps one source: an empty list fails the server function's URL encoding
                            on_toggle=move |on: bool| value.update(|v| if on { v.push(source) } else if v.len() > 1 { v.retain(|s| *s != source) })
                            on_text="Enabled"
                            off_text="Disabled"
                        />
                        <button
                            class="btn-primary btn-outline"
                            disabled=pos.is_none_or(|i| i == 0)
                            on:click=move |_| if let Some(i) = pos { swap(i.saturating_sub(1), i) }
                        >"▲"</button>
                        <button
                            class="btn-primary btn-outline"
                            disabled=pos.is_none_or(|i| i == last)
                            on:click=move |_| if let Some(i) = pos { swap(i, i + 1) }
                        >"▼"</button>
                    </div>
                }).collect_view()
            }}
        </div>
    }
}
