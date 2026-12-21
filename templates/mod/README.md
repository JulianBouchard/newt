# {{project-name}}

A [newt](https://github.com/JulianBouchard/newt) mod. It adds a note to the
end of every agent's system prompt:

```toml
[mods.{{project-name | remove_first: "newt-mod-"}}]
note = "Answer in the language the person writes in."
```

Build a newt with it:

```sh
newt build {{project-name}}=git:https://github.com/you/{{project-name}}#v0.1.0
```
