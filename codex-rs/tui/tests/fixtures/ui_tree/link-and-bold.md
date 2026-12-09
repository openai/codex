# Input

```
{
  "type": "text",
  "children": [
    {
      "type": "link",
      "props": {"href": "https://example.com/pr/42"},
      "children": ["PR"]
    },
    "\n",
    {"type": "bold", "children": ["done"]}
  ]
}
```

# Render(7,2) @ c00a22182a9a5e8886335857b871ba3f6720d8419b6b15ca95e58632f8f47565

```
PR
done
```

## Styles

```
[
  {
    "at": [0, 0],
    "text": "PR",
    "modifiers": ["UNDERLINED"],
    "href": "https://example.com/pr/42"
  },
  {"at": [0, 1], "text": "done", "modifiers": ["BOLD"]}
]
```
