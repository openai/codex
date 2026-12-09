# Input

```json
{
  "type": "col",
  "props": {
    "gap": 1
  },
  "children": [
    {
      "type": "text",
      "props": {
        "color": "white"
      },
      "children": [
        {
          "type": "text",
          "children": [
            "First paragraph with ",
            {
              "type": "bold",
              "children": [
                "white emphasis"
              ]
            }
          ]
        },
        "\n",
        {
          "type": "text",
          "children": [
            "Second paragraph with ",
            {
              "type": "text",
              "props": {
                "color": "yellow"
              },
              "children": [
                {
                  "type": "italic",
                  "children": [
                    "gold emphasis"
                  ]
                }
              ]
            },
            " and white text again."
          ]
        }
      ]
    },
    {
      "type": "text",
      "children": [
        "Standalone prose"
      ]
    }
  ]
}
```

# Render(60,5) @ e1e1b19d252a63c3124d622b90e60bd7398fd63a0ae9dde9036ce76ad36ee59b

```
First paragraph with white emphasis
Second paragraph with gold emphasis and white text again.

Standalone prose
```

## Styles

```
[
  {"at": [0, 0], "text": "First paragraph with ", "fg": "gray"},
  {"at": [21, 0], "text": "white emphasis", "fg": "gray", "modifiers": ["BOLD"]},
  {"at": [0, 1], "text": "Second paragraph with ", "fg": "gray"},
  {"at": [22, 1], "text": "gold emphasis", "fg": "yellow", "modifiers": ["ITALIC"]},
  {"at": [35, 1], "text": " and white text again.", "fg": "gray"}
]
```
