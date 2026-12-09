# Input

```json
{
  "type": "col",
  "props": {"gap": 0},
  "children": [
    {
      "type": "row",
      "props": {"gap": 0},
      "children": [
        {
          "type": "text",
          "props": {"maxLines": 1},
          "children": [
            {
              "type": "row",
              "props": {"gap": 1, "justify": "end", "wrap": "wrap"},
              "children": [
                {"type": "text", "children": ["X"]},
                {"type": "text", "children": ["Y"]}
              ]
            }
          ]
        },
        "B"
      ]
    },
    "C"
  ]
}
```

# Render(3,2) @ a8eca171082d8b7bf316f83e2a16c9c7d300a8590b3c5d2773debab30e7e86bf

```
X…B
C
```

# Render(3,1) both-markers @ d65d1e90b303b0bfdb7ad93ea1b467de04adf66f184494839624998d96928f34

```
X……
```

# Render(4,2) fits @ 6cb7d5289dfa68bfb67c7418abebd9662a5e24ecb3807f9f254ddd0bec3b77df

```
X YB
C
```
