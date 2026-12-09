# Input

```json
{
  "type": "text",
  "children": [
    "This sentence has ",
    {"type": "italic", "children": ["italic"]},
    " emphasis."
  ]
}
```

# Render(34,2) @ 354db3d06b4023c3e82019c906595f4744c896233aca4b3a1e0015c1f3abdf78

```
This sentence has italic emphasis.
```

## Styles

```
[
  {"at":[18,0],"text":"italic","modifiers":["ITALIC"]}
]
```

# Render(24,3) at-word-boundary @ a6ea0a36235d58900fefad50739b885d8c6ff7fb1f46848249f66ed4a0a7110b

```
This sentence has italic
emphasis.
```

## Styles

```
[
  {"at":[18,0],"text":"italic","modifiers":["ITALIC"]}
]
```

# Render(23,3) below-word-boundary @ 97c39b58d9de974175ac023d1cde30f83e24404e9ed53e918606ea503f3e201c

```
This sentence has
italic emphasis.
```

## Styles

```
[
  {"at":[0,1],"text":"italic","modifiers":["ITALIC"]}
]
```
